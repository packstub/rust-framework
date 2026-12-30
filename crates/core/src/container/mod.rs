#[doc(hidden)]
pub mod binding;
mod bindings;
mod callback;
mod lazy;
mod services;

#[doc(hidden)]
pub use bindings::Bindings;
pub use callback::Requirement;
#[doc(hidden)]
pub use callback::{BoxedCall, boxed, describe};
pub use callback::{Callback, CallbackResult};
#[doc(hidden)]
pub use lazy::{Lazy, LazyDriver};
#[doc(hidden)]
pub use services::{BuildScope, Services};
pub use services::{Container, ContainerInternals};

use std::any::{TypeId, type_name};
use std::fmt;
use std::future::Future;
use std::ops::Deref;
use std::panic::Location;
use std::sync::Arc;

use axum_core::extract::FromRequestParts;
use http::request::Parts;

use crate::context::{Context, Internals};
use crate::error::ErrorInternals as _;
use crate::error::{Error, Result};

/// Registers a singleton service: an async function as the factory of the service it returns, or
/// a struct built from its fields. The container builds the service the first time something
/// resolves it, and shares it from then on.
///
/// A function returns `laravel::Result<T>`, where `T` is the service. If it fails, the next
/// resolution runs it again. The container resolves the function's arguments as it builds the
/// service: [`Inject<T>`] and `Arc<T>` for other services,
/// [`Section<T>`](struct@crate::config::Section) for a config section, and a [`Container`] for
/// services the factory decides to resolve as it runs.
///
/// On a struct, the container resolves each field marked `#[inject]` as it resolves a function's
/// arguments. It starts every other field from its type's [`Default`], which suits state that the
/// service changes as it's used.
///
/// Applications discover these services in their `app` library crate, and packages opt in with
/// [`Registrar::discover`]. Discovered services register after providers' services and before the
/// application's `with_services` callbacks, so the application can still replace them. Declare the
/// module that holds the service with `mod`. Otherwise, Rust doesn't compile the module, and the
/// application doesn't discover the service.
///
/// `#[singleton(as = dyn Trait)]` also registers the service under a trait contract, as the
/// same instance. Repeat `as = ..` for several contracts. For a service built anew on every
/// resolution, use [`#[bind]`](bind).
///
/// ```
/// use laravel::config::Section;
/// use laravel::container::{Inject, singleton};
///
/// pub struct StripeConfig { key: String }
/// pub struct HttpClient;
/// pub struct Stripe { key: String }
///
/// pub trait Billing: Send + Sync {}
/// impl Billing for Stripe {}
///
/// #[singleton(as = dyn Billing)]
/// async fn stripe(config: Section<StripeConfig>, http: Inject<HttpClient>) -> laravel::Result<Stripe> {
///     Ok(Stripe { key: config.key.clone() })
/// }
/// ```
///
/// ```
/// use std::sync::Arc;
/// use std::sync::atomic::AtomicU64;
/// use laravel::container::singleton;
///
/// pub struct Inventory;
/// pub struct Stripe;
///
/// #[singleton]
/// pub struct Checkout {
///     #[inject]
///     inventory: Arc<Inventory>,
///     #[inject]
///     stripe: Arc<Stripe>,
///     orders: AtomicU64,
/// }
/// ```
///
/// ```compile_fail
/// #[laravel::container::singleton]
/// async fn invalid(number: u32) -> laravel::Result<String> { Ok(number.to_string()) }
/// ```
pub use laravel_rust_macros::singleton;

/// Registers a transient service, built anew on every resolution: an async function as its
/// factory, or a struct built from its fields.
///
/// It takes the same functions, structs, and `as = dyn Trait` contracts as
/// [`#[singleton]`](singleton). Each resolution runs in the context that asks for the service, so
/// in a request the service may read the request's [context values](crate::context). A contract
/// has the same lifetime as its service, so `#[bind(as = dyn Trait)]` builds the concrete service
/// anew on each resolution.
///
/// ```
/// use laravel::container::bind;
///
/// pub struct TenantReports { tenant: Option<String> }
///
/// #[bind]
/// async fn tenant_reports() -> laravel::Result<TenantReports> {
///     Ok(TenantReports { tenant: laravel::context::get("tenant") })
/// }
/// ```
///
/// ```
/// use laravel::container::bind;
///
/// #[bind]
/// pub struct Report {
///     rows: Vec<String>,
/// }
/// ```
pub use laravel_rust_macros::bind;

/// A value a [`#[singleton]`](singleton) or [`#[bind]`](bind) function or `#[inject]` field
/// receives as its service is built.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be given to a service as it's built",
    label = "expected `Inject<T>`, `Arc<T>`, `Section<T>` or `Container`",
    note = "services receive other services as `Inject<T>` or `Arc<T>`, config sections as `Section<T>`, \
            and a `Container` for anything else; leave a struct's field without `#[inject]` to use its default"
)]
pub trait __Dependency: Sized + Send + 'static {
    fn resolve(container: &Container) -> impl Future<Output = Result<Self>> + Send;
}

impl<T: ?Sized + Send + Sync + 'static> __Dependency for Inject<T> {
    async fn resolve(container: &Container) -> Result<Self> {
        container.resolve().await.map(Inject)
    }
}

impl<T: ?Sized + Send + Sync + 'static> __Dependency for Arc<T> {
    async fn resolve(container: &Container) -> Result<Self> {
        container.resolve().await
    }
}

impl __Dependency for Container {
    async fn resolve(container: &Container) -> Result<Self> {
        Ok(container.clone())
    }
}

/// A service or config section that a job, listener, callback, feature or command receives as it runs,
/// resolved in the current context for the `owner` it names in errors.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`{Self}` can't be injected",
    label = "expected `Inject<T>` or `Section<T>`",
    note = "take services as `Inject<T>` and config sections as `Section<T>`"
)]
pub trait __Injectable: sealed::Injectable + Sized + Send + 'static {
    fn resolve(owner: &'static str) -> impl Future<Output = Result<Self>> + Send;

    /// The service this injects, so its owner can check that it's registered before it runs.
    fn requirement() -> Option<Requirement> {
        None
    }
}

impl<T: ?Sized + Send + Sync + 'static> __Injectable for Inject<T> {
    fn resolve(owner: &'static str) -> impl Future<Output = Result<Self>> + Send {
        let context = Context::expect(owner);

        async move {
            inject(&context)
                .await
                .map_err(|error| error.context(format!("injecting `{owner}` failed")))
        }
    }

    fn requirement() -> Option<Requirement> {
        Some(Requirement {
            type_id: TypeId::of::<T>(),
            name: type_name::<T>(),
        })
    }
}

impl<T: Send + Sync + 'static> __Injectable for crate::config::Section<T> {
    fn resolve(owner: &'static str) -> impl Future<Output = Result<Self>> + Send {
        std::future::ready(Self::of(Context::expect(owner).config()))
    }
}

mod sealed {
    pub trait Injectable {}
    impl<T: ?Sized + Send + Sync + 'static> Injectable for super::Inject<T> {}
    impl<T: Send + Sync + 'static> Injectable for crate::config::Section<T> {}
}

/// Resolves a service from the container, from anywhere the application runs.
///
/// Handlers usually take an [`Inject`] argument instead. Use `resolve` in code that has no such
/// argument, such as a scheduled task or the closure given to [`once`](crate::once()).
///
/// ```no_run
/// # #[derive(Clone)] pub struct Plan;
/// pub struct Billing;
/// impl Billing { async fn plan(&self) -> Option<Plan> { None } }
///
/// pub async fn plan() -> laravel::Result<Option<Plan>> {
///     Ok(laravel::resolve::<Billing>().await?.plan().await)
/// }
/// ```
///
/// The container builds a singleton on its first resolution and a transient service on every
/// resolution.
///
/// # Errors
///
/// Fails when no service is registered as `T`, when its factory fails or panics, or when the
/// service depends on itself, such as when its own factory resolves it.
///
/// # Panics
///
/// Panics outside the application. See [`Context`].
#[track_caller]
pub fn resolve<T: ?Sized + Send + Sync + 'static>() -> impl Future<Output = Result<Inject<T>>> + Send {
    let caller = Location::caller();
    async move {
        let context = Context::expect_for("laravel::resolve()", caller);
        inject(&context).await.map_err(|error| {
            if context.services().is_registered(TypeId::of::<T>()) {
                error
            } else {
                error.at(caller)
            }
        })
    }
}

/// A service from the container, as a handler or middleware argument.
///
/// `Inject<T>` dereferences to `T`.
///
/// ```
/// use laravel::container::Inject;
///
/// pub struct Stripe { key: String }
/// impl Stripe { async fn charge(&self, cents: u64) {} }
///
/// async fn checkout(stripe: Inject<Stripe>) -> &'static str {
///     stripe.charge(2_000).await;
///
///     "Paid"
/// }
/// ```
///
/// `T` may be a trait object, such as `Inject<dyn CacheStore>`, registered with
/// [`Registrar::instance_as`], [`Registrar::singleton_as`], or [`Registrar::bind_as`]. Cloning an
/// `Inject` shares the same service and doesn't require `T: Clone`.
///
/// If no service is registered as `T`, or building the service fails, the request fails with a
/// server error, and the framework reports the error.
pub struct Inject<T: ?Sized>(Arc<T>);

impl<T: ?Sized> Deref for Inject<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T: ?Sized> Clone for Inject<T> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

/// Converts the injection into the shared handle, to keep the service in another value's
/// `Arc<T>` field.
///
/// ```
/// use std::sync::Arc;
/// use laravel::container::Inject;
///
/// pub struct Stripe;
/// pub struct Checkout { stripe: Arc<Stripe> }
///
/// async fn checkout(stripe: Inject<Stripe>) {
///     let checkout = Checkout { stripe: stripe.into() };
/// }
/// ```
impl<T: ?Sized> From<Inject<T>> for Arc<T> {
    fn from(service: Inject<T>) -> Self {
        service.0
    }
}

/// Wraps a shared handle as an injection, such as to call a service function or a handler yourself
/// in a test.
///
/// ```
/// use std::sync::Arc;
/// use laravel::container::Inject;
///
/// pub struct Stripe;
///
/// let stripe: Inject<Stripe> = Arc::new(Stripe).into();
/// ```
impl<T: ?Sized> From<Arc<T>> for Inject<T> {
    fn from(service: Arc<T>) -> Self {
        Self(service)
    }
}

impl<T: ?Sized + fmt::Debug> fmt::Debug for Inject<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Where the route handling a request was registered, which the error of an unregistered
/// `Inject<T>` argument points to.
#[derive(Debug, Clone, Copy)]
pub struct RouteLocation(pub &'static Location<'static>);

impl<S, T> FromRequestParts<S> for Inject<T>
where
    S: Send + Sync,
    T: ?Sized + Send + Sync + 'static,
{
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self> {
        let context = Context::current();
        let services = if let Some(services) = parts.extensions.get::<Services>() {
            services.clone()
        } else if let Some(context) = &context {
            context.services().clone()
        } else {
            return Err(unregistered(type_name::<T>(), ""));
        };

        services.resolve().await.map(Inject).map_err(|error| {
            let location = context
                .as_ref()
                .and_then(|context| Some(context.request()?.route()?.location))
                .or_else(|| parts.extensions.get::<RouteLocation>().map(|location| location.0));
            match location {
                Some(location) if !services.is_registered(TypeId::of::<T>()) => error.at(location),
                _ => error,
            }
        })
    }
}

pub(crate) async fn inject<T: ?Sized + Send + Sync + 'static>(context: &Context) -> Result<Inject<T>> {
    context.services().resolve_for(context.build_scope()).await.map(Inject)
}

/// A service that is already built, for a synchronous `helper` that can't wait for a factory.
///
/// # Panics
///
/// Panics outside an application's context, or when the service was registered with a factory and
/// not with `app.instance(..)`. The message names the `helper`.
#[track_caller]
pub fn built<T: ?Sized + Send + Sync + 'static>(helper: &str) -> Inject<T> {
    let context = Context::expect(helper);
    let Some(service) = context.services().built() else {
        panic!(
            "`{helper}` needs `{}` registered with `app.instance(..)`, since it can't wait for a factory",
            type_name::<T>()
        )
    };

    Inject(service)
}

pub(crate) fn unregistered(name: &str, needed_by: &str) -> Error {
    crate::error::fail(format!(
        "there's no `{name}` service{needed_by}: register it with a `#[singleton]` function, `app.singleton(..)` \
         or `app.instance(..)` (use `#[singleton(as = ..)]`, `app.singleton_as(..)` or `app.instance_as(..)` for \
         trait objects)"
    ))
}
