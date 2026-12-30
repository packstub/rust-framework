//! `laravel::event`, which the `laravel-rust` package documents.

mod broadcast;
mod fake;
mod queued;

pub use fake::{EventFake, fake};
#[doc(hidden)]
pub use queued::__Queued;
pub use queued::{Queued, QueuedListener};

use std::any::{TypeId, type_name};
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::future::Future;
use std::ops::Deref;
use std::panic::Location;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use laravel_core::event::{Failure, Payload};

use crate::Result;
use crate::container::{__Injectable, CallbackResult, Inject, Services};
use crate::context::{Context, Internals};

/// Mark an async function as an event listener.
///
/// Applications discover the tagged functions in their `app` library crate automatically. A
/// package, or an application whose library has another name, opts in with
/// [`Dispatcher::discover`].
///
/// The function's first argument is an [`Event<T>`](struct@Event). Up to fifteen `Inject<T>`
/// services and [`Section<T>`](struct@crate::config::Section) config sections may follow it. The
/// function returns `()` or `laravel::Result<()>`. The attribute rejects generic, unsafe, and
/// non-async functions. `#[listener(at_dispatch)]` registers the function with
/// [`Dispatcher::listen_at_dispatch`] instead of [`Dispatcher::listen`].
///
/// ```
/// use laravel::event::{Event, listener};
///
/// struct OrderPlaced;
///
/// #[listener]
/// async fn send_receipt(_: Event<OrderPlaced>) {}
///
/// #[listener(at_dispatch)]
/// async fn reserve_stock(_: Event<OrderPlaced>) {}
/// ```
///
/// `#[listener(queued)]` makes a [`QueuedListener`]. Dispatching the event pushes a [`Queued`]
/// job that holds the event, and a queue worker runs the listener later. The event must derive
/// [`Queueable`](derive@crate::queue::Queueable), so the queue stores the event's model fields
/// as their keys. [`Created<M>`](crate::model::Created) and [`Updated<M>`](crate::model::Updated)
/// are queueable too. [`Deleted<M>`](crate::model::Deleted) isn't, because its row no longer
/// exists.
///
/// After the event, a queued listener may take `Inject<T>` services,
/// [`Section<T>`](struct@crate::config::Section) config sections, and an
/// [`&Attempt`](crate::queue::Attempt). The attribute turns the function into a unit struct with
/// the function's name, and [`Dispatcher::listen`] also accepts that struct. A queued listener
/// takes the `name`, `queue`, `tries`, `max_errors`, `backoff`, `timeout`, `retry_for`,
/// `debounce_for`, `max_wait`, and `fail_when_missing_models` options of
/// [`#[job]`](macro@crate::queue::job), and these two options of its own:
///
/// | Option | Meaning |
/// | --- | --- |
/// | `connection = "redis"` | The connection to push the job to, instead of the default |
/// | `delay = 10.minutes()` | How long the job waits before a worker may run it |
///
/// ```no_run
/// use laravel::event::{Event, listener};
/// use laravel::queue::Attempt;
///
/// #[derive(laravel::event::Event, laravel::queue::Queueable)]
/// pub struct OrderPlaced {
///     pub order_id: i64,
/// }
///
/// #[listener(queued, queue = "emails", tries = 3, backoff = 1.minutes())]
/// async fn send_receipt(event: Event<OrderPlaced>, attempt: &Attempt) -> laravel::Result<()> {
///     Ok(())
/// }
/// ```
///
/// You may also place `#[listener(queued)]` on a struct's `impl` block. The block defines an
/// async `handle` function and may define optional `failed`, `should_queue`, `middleware`, and
/// `debounce_id` functions. None of these functions take `self`. `handle` and `failed` take the
/// `Event<T>` first, and the other functions take `&T`.
///
/// ```no_run
/// use laravel::event::{Event, listener};
/// # #[derive(laravel::event::Event, laravel::queue::Queueable)]
/// # pub struct OrderPlaced { pub order_id: i64, pub total: i64 }
///
/// pub struct RewardGiftCard;
///
/// #[listener(queued)]
/// impl RewardGiftCard {
///     fn should_queue(event: &OrderPlaced) -> bool {
///         event.total >= 5000
///     }
///
///     async fn handle(event: Event<OrderPlaced>) -> laravel::Result<()> {
///         Ok(())
///     }
///
///     async fn failed(event: Event<OrderPlaced>, error: &laravel::Error) {}
/// }
/// ```
///
/// ```compile_fail
/// #[laravel::event::listener]
/// fn invalid() {}
/// ```
///
/// ```compile_fail
/// struct NotSerializable;
/// #[laravel::event::listener(queued)]
/// async fn invalid(_: laravel::event::Event<NotSerializable>) {}
/// ```
///
/// ```compile_fail
/// #[laravel::event::listener]
/// async fn invalid(_: laravel::event::Event<String>) -> bool { false }
/// ```
pub use laravel_rust_queue_macros::listener;

/// Give an event type `dispatch` and `dispatch_background` methods.
///
/// `OrderPlaced { .. }.dispatch().await?` calls [`dispatch`], and `.dispatch_background()?`
/// calls [`dispatch_background`]. Those functions accept any `Send + Sync + 'static` type, so
/// the derive adds only the two methods.
///
/// `#[event(at_dispatch)]` runs every listener of the event as soon as the event is dispatched,
/// inside any active database transaction. It has the same effect as registering each listener
/// with [`Dispatcher::listen_at_dispatch`]. Generic event types can't use this option.
///
/// ```no_run
/// use laravel::event::Event;
///
/// #[derive(Event)]
/// #[event(at_dispatch)]
/// struct OrderPlaced {
///     id: u64,
/// }
///
/// async fn place_order() -> laravel::Result<()> {
///     OrderPlaced { id: 42 }.dispatch().await?;
///     OrderPlaced { id: 42 }.dispatch_background()?;
///     Ok(())
/// }
/// ```
///
/// ```compile_fail
/// #[derive(laravel::event::Event)]
/// #[event(at_dispatch)]
/// struct Invalid<T>(T);
/// ```
pub use laravel_rust_queue_macros::Event;

/// A read-only handle to an event shared by every listener of one dispatch.
///
/// `Event<T>` dereferences to `T`. Cloning an `Event<T>` copies the handle and doesn't clone the
/// event. An event type needs only `Send + Sync + 'static`. It doesn't need any derive or
/// framework trait.
///
/// ```
/// use laravel::event::Event;
///
/// struct OrderPlaced {
///     id: u64,
/// }
///
/// async fn send_receipt(event: Event<OrderPlaced>) {
///     println!("Sending the receipt for order {}", event.id);
/// }
/// ```
pub struct Event<T>(Arc<T>);

impl<T> Event<T> {
    /// The event a listener receives. The field stays private, so `event.0` reads the event's own
    /// first field through `Deref`.
    #[doc(hidden)]
    pub const fn __new(event: Arc<T>) -> Self {
        Self(event)
    }
}

impl<T> Deref for Event<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> Clone for Event<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<T: fmt::Debug> fmt::Debug for Event<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// An event's type, so dispatch compiles once instead of once per event type.
#[derive(Clone, Copy)]
struct Kind {
    id: TypeId,
    name: &'static str,
}

impl Kind {
    fn of<E: 'static>() -> Self {
        Self {
            id: TypeId::of::<E>(),
            name: type_name::<E>(),
        }
    }
}

type Call = Box<dyn Fn(Payload) -> BoxFuture<'static, Result<()>> + Send + Sync>;

struct Registered {
    call: Call,
    /// The event's type name, which `event:list` shows.
    event: &'static str,
    /// The listener's type name, which `event:list` shows.
    listener: &'static str,
    queued: bool,
    at_dispatch: bool,
}

/// The application's event listeners, registered during setup and read-only after boot.
///
/// Service providers register their listeners first. The application then discovers the
/// `#[listener]` functions in the `app` crate, and runs its `with_events` hooks last. A listener
/// registered twice runs twice, but the dispatcher discovers each crate only once.
#[derive(Default)]
pub struct Dispatcher {
    listeners: HashMap<TypeId, Vec<Registered>>,
    discovered: HashSet<String>,
    fakes: fake::Fakes,
}

impl Dispatcher {
    /// Append a listener, and return `self` for more registrations.
    ///
    /// The listener is an async function or closure whose first argument is the
    /// [`Event<T>`](struct@Event). `Inject<T>` services and `Section<T>` config sections may follow
    /// the event. The listener returns `()` or `laravel::Result<()>`.
    ///
    /// Inside a database transaction, dispatching holds the listener until the outermost
    /// transaction commits, and discards the listener if the transaction rolls back.
    ///
    /// ```
    /// use laravel::event::{Dispatcher, Event};
    ///
    /// struct OrderPlaced;
    ///
    /// async fn send_receipt(_: Event<OrderPlaced>) {}
    ///
    /// Dispatcher::default().listen(send_receipt);
    /// ```
    pub fn listen<E, Args, H>(&mut self, listener: H) -> &mut Self
    where
        E: Send + Sync + 'static,
        H: Listener<E, Args>,
    {
        self.register(listener, type_name::<H>(), false, H::__QUEUED)
    }

    /// Append a listener that runs as soon as the event is dispatched, and return `self` for more
    /// registrations.
    ///
    /// [`dispatch`] runs this listener before it returns, inside any active database transaction.
    /// The listener's writes commit or roll back with the transaction, and the listener's error
    /// fails the dispatch. The event's other listeners still wait for the commit. Outside a
    /// transaction, this listener runs in registration order like any other listener.
    ///
    /// ```
    /// use laravel::event::{Dispatcher, Event};
    ///
    /// struct OrderPlaced;
    ///
    /// async fn reserve_stock(_: Event<OrderPlaced>) {}
    ///
    /// Dispatcher::default().listen_at_dispatch(reserve_stock);
    /// ```
    pub fn listen_at_dispatch<E, Args, H>(&mut self, listener: H) -> &mut Self
    where
        E: Send + Sync + 'static,
        H: Listener<E, Args>,
    {
        self.register(listener, type_name::<H>(), true, H::__QUEUED)
    }

    /// Append a queued listener by its type, as `#[listener(queued)]` discovery does, since a
    /// listener struct may have fields its registration can't fill.
    #[doc(hidden)]
    pub fn __listen_queued<L: QueuedListener>(&mut self) -> &mut Self {
        self.register(queued::push::<L>, type_name::<L>(), false, true)
    }

    fn register<E, Args, H>(&mut self, listener: H, name: &'static str, at_dispatch: bool, queued: bool) -> &mut Self
    where
        E: Send + Sync + 'static,
        H: Listener<E, Args>,
    {
        let listener = Arc::new(listener);
        let call: Call = Box::new(move |event| {
            let listener = Arc::clone(&listener);
            Box::pin(async move {
                let event = event
                    .downcast::<E>()
                    .unwrap_or_else(|_| unreachable!("listener payload type matches its registry key"));
                listener.call(Event(event)).await
            })
        });
        self.listeners.entry(TypeId::of::<E>()).or_default().push(Registered {
            call,
            event: type_name::<E>(),
            listener: name,
            queued,
            at_dispatch,
        });

        self
    }

    /// Append the `#[listener]` functions of the crate named `crate_name`, and return `self` for
    /// more registrations.
    ///
    /// The listeners are appended in order of their full paths. Applications discover the `app`
    /// crate automatically, after providers register their listeners and before the `with_events`
    /// hooks run. To opt in from a package's service provider, or from an application whose library
    /// has another name, pass `env!("CARGO_CRATE_NAME")`. Discovery finds listeners only in the
    /// crate's compiled modules, and each dispatcher discovers a crate only once.
    ///
    /// ```
    /// laravel::Application::configure().with_events(|events, _| {
    ///     events.discover(env!("CARGO_CRATE_NAME"));
    /// });
    /// ```
    pub fn discover(&mut self, crate_name: &str) -> &mut Self {
        if !self.discovered.insert(crate_name.to_owned()) {
            return self;
        }

        let mut listeners: Vec<_> = inventory::iter::<__Registration>
            .into_iter()
            .filter(|listener| listener.crate_name == crate_name)
            .collect();
        listeners.sort_unstable_by_key(|listener| (listener.name)());

        for listener in listeners {
            (listener.register)(self);
        }

        self
    }

    fn of(services: &Services) -> Inject<Self> {
        Inject::from(
            services
                .built()
                .expect("the application registers its dispatcher as an instance"),
        )
    }

    async fn run(&self, kind: Kind, event: Payload, options: crate::broadcast::Options) -> Result<()> {
        if self.record_if_faked(kind, &event) {
            return Ok(());
        }

        self.deliver(kind, event, options, |_| true).await
    }

    /// Broadcast the event, then run the selected listeners.
    async fn deliver(
        &self,
        kind: Kind,
        event: Payload,
        options: crate::broadcast::Options,
        selected: fn(&Registered) -> bool,
    ) -> Result<()> {
        crate::broadcast::dispatch(kind.id, kind.name, event.as_ref(), options).await?;
        self.run_listeners(kind.id, event, selected).await
    }

    async fn run_listeners(&self, id: TypeId, event: Payload, selected: fn(&Registered) -> bool) -> Result<()> {
        let Some(listeners) = self.listeners.get(&id) else {
            return Ok(());
        };
        for listener in listeners.iter().filter(|listener| selected(listener)) {
            (listener.call)(Arc::clone(&event)).await?;
        }

        Ok(())
    }
}

impl fmt::Debug for Dispatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dispatcher")
            .field("event_types", &self.listeners.len())
            .field("discovered", &self.discovered)
            .finish_non_exhaustive()
    }
}

/// Whether the current application has registered any listeners for `E`.
///
/// Queued listeners and listeners that run at dispatch count. Broadcasting and
/// [faking](fn@fake) an event don't register listeners.
///
/// # Panics
///
/// Panics outside an application context.
#[track_caller]
pub fn has_listeners<E: Send + Sync + 'static>() -> bool {
    let context = Context::expect("laravel::event::has_listeners()");
    let dispatcher = Dispatcher::of(context.services());
    dispatcher.listeners.contains_key(&TypeId::of::<E>())
}

/// Dispatch an event and await its listeners in registration order.
///
/// Dispatching runs every listener registered for this exact event type. When the event
/// implements [`Broadcast`](crate::broadcast::Broadcast), it's broadcast first. An event with no
/// listeners dispatches successfully. The first error stops the dispatch and returns to the
/// caller, and earlier listeners' side effects stay in place. Cancelling the returned future
/// drops the current listener's future and skips the remaining listeners. Listeners run in the
/// caller's task and context, so they resolve the same service instances as the caller.
///
/// Inside a database transaction, dispatching runs only the listeners registered with
/// [`Dispatcher::listen_at_dispatch`], or every listener of an
/// [`#[event(at_dispatch)]`](derive@Event) event, and then returns. It holds the broadcast and
/// the other listeners until the outermost transaction commits, and discards them if the
/// transaction rolls back. The held listeners run in the task that commits. If a held listener
/// fails, the transaction returns an [`AfterCommitError`](crate::db::AfterCommitError), and the
/// data stays committed.
///
/// # Errors
///
/// Returns a broadcast failure, a failure to resolve a listener's services, or the first
/// listener's error.
///
/// # Panics
///
/// Awaiting panics outside a request, a command, or an
/// [`Application::scope`](crate::Application::scope).
///
/// ```no_run
/// struct OrderPlaced {
///     id: u64,
/// }
///
/// async fn place_order() -> laravel::Result<()> {
///     laravel::event::dispatch(OrderPlaced { id: 42 }).await?;
///
///     Ok(())
/// }
/// ```
#[track_caller]
pub fn dispatch<E: Send + Sync + 'static>(event: E) -> impl Future<Output = Result<()>> + Send {
    dispatch_with(event, crate::broadcast::Options::default())
}

/// Dispatch an event from a crate below the dispatcher.
pub fn dispatch_erased_event(
    id: TypeId,
    name: &'static str,
    event: Payload,
    failure: Failure,
    caller: &'static Location<'static>,
) -> BoxFuture<'static, Result<()>> {
    Box::pin(dispatch_erased(
        Kind { id, name },
        event,
        crate::broadcast::Options::default(),
        failure,
        caller,
    ))
}

#[track_caller]
fn dispatch_with<E: Send + Sync + 'static>(
    event: E,
    options: crate::broadcast::Options,
) -> BoxFuture<'static, Result<()>> {
    Box::pin(dispatch_erased(
        Kind::of::<E>(),
        Arc::new(event),
        options,
        Failure::Propagate,
        Location::caller(),
    ))
}

// Resolves on first poll so `event::dispatch(...)` created outside a scope works when awaited in one...
async fn dispatch_erased(
    kind: Kind,
    event: Payload,
    options: crate::broadcast::Options,
    failure: Failure,
    caller: &'static Location<'static>,
) -> Result<()> {
    let context = Context::expect_for("laravel::event::dispatch()", caller);
    let dispatcher = Dispatcher::of(context.services());

    #[cfg(not(feature = "database"))]
    let _ = failure;
    #[cfg(feature = "database")]
    if crate::db::callbacks::current().is_some() && !runs_at_dispatch(kind.id) {
        return hold(dispatcher, kind, event, options, failure).await;
    }

    dispatcher.run(kind, event, options).await
}

#[cfg(feature = "database")]
async fn hold(
    dispatcher: Inject<Dispatcher>,
    kind: Kind,
    event: Payload,
    options: crate::broadcast::Options,
    failure: Failure,
) -> Result<()> {
    // A fake records the event at the commit, so a rolled-back event isn't recorded...
    if dispatcher.is_faked(kind.id) {
        return failure
            .after_commit(async move { dispatcher.run(kind, event, options).await })
            .await;
    }

    dispatcher
        .run_listeners(kind.id, Arc::clone(&event), |listener| listener.at_dispatch)
        .await?;
    failure
        .after_commit(async move {
            dispatcher
                .deliver(kind, event, options, |listener| !listener.at_dispatch)
                .await
        })
        .await
}

/// Dispatch an event in a background task, without waiting for its listeners.
///
/// The task broadcasts a [`Broadcast`](crate::broadcast::Broadcast) event first, then runs the
/// listeners in order, in the caller's context and tracing span. The error handler reports
/// the listeners' errors and panics. The task runs in this process, so it isn't durable and
/// isn't retried. Server shutdown and the end of a console command wait for the task until
/// their deadline, then cancel it. Nested command invocations, test command invocations, and
/// runtimes that the application doesn't manage don't wait for the task.
///
/// Inside a database transaction, the task starts when the outermost transaction commits, and a
/// rollback discards the event. Listeners marked `at_dispatch` also wait for the commit, because
/// a background task can't join the transaction.
///
/// # Errors
///
/// Fails when shutdown has begun, or when there's no Tokio runtime to run the task.
///
/// # Panics
///
/// Panics outside a request, a command, or an [`Application::scope`](crate::Application::scope).
///
/// ```no_run
/// struct OrderPlaced {
///     id: u64,
/// }
///
/// async fn place_order() -> laravel::Result<()> {
///     laravel::event::dispatch_background(OrderPlaced { id: 42 })?;
///
///     Ok(())
/// }
/// ```
#[track_caller]
pub fn dispatch_background<E: Send + Sync + 'static>(event: E) -> Result<()> {
    const HELPER: &str = "laravel::event::dispatch_background()";
    let context = Context::expect(HELPER);
    let dispatcher = Dispatcher::of(context.services());

    #[cfg(feature = "database")]
    if let Some(frame) = crate::db::callbacks::current() {
        let context = context.without_database_transaction();
        return crate::db::callbacks::defer_sync(frame, move || {
            spawn(context, dispatcher, event, Context::committed_work)
        });
    }

    spawn(context, dispatcher, event, Context::background)
}

fn spawn<E: Send + Sync + 'static>(
    context: Context,
    dispatcher: Inject<Dispatcher>,
    event: E,
    admission: fn(&Context) -> Option<crate::foundation::shutdown::Background>,
) -> Result<()> {
    let (runtime, work) = crate::task::admit(&context, admission, "background event dispatch")?;
    let kind = Kind::of::<E>();
    let event: Payload = Arc::new(event);
    if dispatcher.record_if_faked(kind, &event) {
        return Ok(());
    }

    crate::task::run_background(context, &runtime, work, async move {
        dispatcher
            .deliver(kind, event, crate::broadcast::Options::default(), |_| true)
            .await
    });

    Ok(())
}

/// An async function or closure that takes an [`Event<E>`](struct@Event) and injected services.
///
/// Laravel implements this trait for every supported listener signature, and the `Args`
/// parameter lets Rust infer the argument types. Applications register listeners with
/// [`Dispatcher::listen`].
#[diagnostic::on_unimplemented(
    message = "`{Self}` isn't an event listener",
    label = "expected an async function taking `Event<T>`, `Inject<T>` services and `Section<T>` config sections",
    note = "a listener takes `Event<T>`, then up to fifteen `Inject<T>` services or `Section<T>` config sections, and returns `()` or `laravel::Result<()>`"
)]
pub trait Listener<E, Args>: Send + Sync + 'static {
    /// Call the listener after resolving its service arguments in the current context.
    ///
    /// # Errors
    ///
    /// Fails when a service can't be resolved, or returns the listener's error.
    fn call(&self, event: Event<E>) -> impl Future<Output = Result<()>> + Send;

    /// Whether the listener pushes a queued job, which `event:list` shows.
    #[doc(hidden)]
    const __QUEUED: bool = false;
}

macro_rules! listener {
    ($($arg:ident),*) => {
        impl<E, H, F, R, $($arg,)*> Listener<E, ($($arg,)*)> for H
        where E: Send + Sync + 'static,
              H: Fn(Event<E>, $($arg),*) -> F + Send + Sync + 'static,
              F: Future<Output = R> + Send,
              R: CallbackResult,
              $($arg: __Injectable,)*
        {
            async fn call(&self, event: Event<E>) -> Result<()> {
                self(event, $($arg::resolve(type_name::<H>()).await?),*).await.into_result()
            }
        }
    }
}

listener!();
listener!(A1);
listener!(A1, A2);
listener!(A1, A2, A3);
listener!(A1, A2, A3, A4);
listener!(A1, A2, A3, A4, A5);
listener!(A1, A2, A3, A4, A5, A6);
listener!(A1, A2, A3, A4, A5, A6, A7);
listener!(A1, A2, A3, A4, A5, A6, A7, A8);
listener!(A1, A2, A3, A4, A5, A6, A7, A8, A9);
listener!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10);
listener!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11);
listener!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12);
listener!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12, A13);
listener!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12, A13, A14);
listener!(A1, A2, A3, A4, A5, A6, A7, A8, A9, A10, A11, A12, A13, A14, A15);

#[doc(hidden)]
#[derive(Debug)]
pub struct __AtDispatch {
    pub type_id: fn() -> TypeId,
}
inventory::collect!(__AtDispatch);

/// A registered listener, as [`DispatcherInternals::listing`] returns it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listed {
    pub event: &'static str,
    pub listener: &'static str,
    /// Whether the listener runs inside the dispatching transaction.
    pub at_dispatch: bool,
    /// Whether the listener pushes a queued job.
    pub queued: bool,
}

/// What Laravel's own crates inspect on a [`Dispatcher`].
///
/// The `laravel` crate doesn't export this trait, so applications can't call these methods.
pub trait DispatcherInternals {
    /// Each registered listener, grouped by event in order of the events' names, for `event:list`.
    fn listing(&self) -> Vec<Listed>;
}

impl DispatcherInternals for Dispatcher {
    fn listing(&self) -> Vec<Listed> {
        let mut listed: Vec<Listed> = self
            .listeners
            .iter()
            .flat_map(|(id, listeners)| {
                listeners.iter().map(|listener| Listed {
                    event: listener.event,
                    listener: listener.listener,
                    at_dispatch: listener.at_dispatch || runs_at_dispatch(*id),
                    queued: listener.queued,
                })
            })
            .collect();
        // A stable sort keeps each event's listeners in registration order...
        listed.sort_by_key(|listed| listed.event);
        listed
    }
}

fn runs_at_dispatch(id: TypeId) -> bool {
    static EVENTS: std::sync::LazyLock<HashSet<TypeId>> = std::sync::LazyLock::new(|| {
        inventory::iter::<__AtDispatch>
            .into_iter()
            .map(|event| (event.type_id)())
            .collect()
    });

    EVENTS.contains(&id)
}

#[doc(hidden)]
#[derive(Debug)]
pub struct __Registration {
    pub crate_name: &'static str,
    pub name: fn() -> &'static str,
    pub register: fn(&mut Dispatcher),
}
inventory::collect!(__Registration);
