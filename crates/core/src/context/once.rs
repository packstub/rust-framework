use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::hash::{BuildHasher, Hash, RandomState};
use std::panic::{AssertUnwindSafe, Location};
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use futures_util::FutureExt;
use futures_util::future::{BoxFuture, Shared, WeakShared};

use super::Context;
use crate::context::Internals;
use crate::errors::panic;

/// Computes a value once per [context](Context) and returns a clone of it.
///
/// Later calls from the same place in the same context get a clone of the first call's result,
/// including an `Err`. A request is one context, and so is each command, job, and call to
/// [`Application::scope`](crate::Application::scope). To memoize a whole function, use the
/// [`#[laravel::once]`](macro@crate::once) attribute.
///
/// ```no_run
/// # #[derive(Clone)] pub struct Plan;
/// # pub struct Billing;
/// # impl Billing { async fn plan(&self) -> Option<Plan> { None } }
/// /// The team's plan, fetched at most once per request.
/// pub async fn plan() -> laravel::Result<Option<Plan>> {
///     laravel::once(|| async { Ok(laravel::resolve::<Billing>().await?.plan().await) }).await
/// }
/// ```
///
/// Calls that run at the same time, such as Inertia props that resolve concurrently, share one
/// computation. If one call stops waiting, such as when it times out, the computation keeps
/// running for the other calls. Once every call has stopped waiting, Laravel drops the
/// computation, and the next call starts it again. Return an `Arc` to avoid cloning large values.
///
/// The computation must be `Send` and own what it uses, because whichever call is waiting for it
/// drives it.
///
/// The closure can't capture variables. A captured variable wouldn't be part of what identifies
/// the result, so a closure that captures one doesn't compile. The closure reads the context
/// through helpers such as [`resolve`](crate::resolve). Pass any other input as the key of
/// [`once_for`].
///
/// A value can't depend on itself. If its closure computes the same value again, the closure
/// waits forever.
///
/// # Panics
///
/// Panics outside the application, such as in a task spawned without its
/// [`Context`]. If the computation panics, every call waiting for it panics
/// with the same message, and the next call computes the value again.
#[track_caller]
pub fn once<F, Fut, T>(compute: F) -> impl Future<Output = T>
where
    F: FnOnce() -> Fut + 'static,
    Fut: Future<Output = T> + Send + 'static,
    T: Clone + Send + Sync + 'static,
{
    const { assert_captures_nothing::<F>() };

    let caller = Location::caller();
    async move {
        let context = Context::expect_for("laravel::once()", caller);
        let memo = (TypeId::of::<F>(), hash(&()));
        let lookup = {
            let mut compute = Some(compute);
            context
                .memos()
                .lookup(memo, &mut || erased(compute.take().map(|compute| compute())))
        };

        value(&settled(&context, memo, lookup).await)
    }
}

/// Computes a value once per [context](Context) and key, and returns a clone of it.
///
/// Later calls from the same place with an equal key get a clone of the first call's result.
/// `compute` receives the key.
///
/// ```no_run
/// # #[derive(Clone)] pub struct User;
/// # pub struct Users;
/// # impl Users { async fn find(&self, id: u64) -> Option<User> { None } }
/// pub async fn find_user(id: u64) -> laravel::Result<Option<User>> {
///     laravel::once_for(id, |id| async move { Ok(laravel::resolve::<Users>().await?.find(id).await) }).await
/// }
/// ```
///
/// The key holds everything the value depends on besides the context. As with [`once`], the
/// closure can't capture variables:
///
/// ```compile_fail
/// # #[derive(Clone)] pub struct User;
/// # pub struct Users;
/// # impl Users { async fn find(&self, id: u64) -> Option<User> { None } }
/// pub async fn find_user(id: u64) -> laravel::Result<Option<User>> {
///     // Doesn't build: every `id` would get the first one's user...
///     laravel::once(move || async move { Ok(laravel::resolve::<Users>().await?.find(id).await) }).await
/// }
/// # fn main() { let _ = find_user(1); }
/// ```
///
/// # Panics
///
/// Panics outside the application, and when the computation panics, as [`once`] does.
#[track_caller]
pub fn once_for<K, F, Fut, T>(key: K, compute: F) -> impl Future<Output = T>
where
    K: Hash,
    F: FnOnce(K) -> Fut + 'static,
    Fut: Future<Output = T> + Send + 'static,
    T: Clone + Send + Sync + 'static,
{
    const { assert_captures_nothing::<F>() };

    let caller = Location::caller();
    async move {
        let context = Context::expect_for("laravel::once_for()", caller);
        let memo = (TypeId::of::<F>(), hash(&key));
        let lookup = {
            let mut compute = Some((compute, key));
            context
                .memos()
                .lookup(memo, &mut || erased(compute.take().map(|(compute, key)| compute(key))))
        };

        value(&settled(&context, memo, lookup).await)
    }
}

const fn assert_captures_nothing<F>() {
    assert!(
        size_of::<F>() == 0,
        "the closure given to `laravel::once` or `laravel::once_for` captures variables, which would be \
         ignored when looking up its result: pass them as `once_for`'s key"
    );
}

/// A memoized value. The memos hold every value as this one type, so the code that looks up, awaits,
/// and settles a memo compiles once instead of once per value type.
type Value = Arc<dyn Any + Send + Sync>;

/// The future a closure returned, resolving to its value as a [`Value`].
fn erased<Fut>(future: Option<Fut>) -> BoxFuture<'static, Value>
where
    Fut: Future<Output: Send + Sync + 'static> + Send + 'static,
{
    let future = future.unwrap_or_else(|| unreachable!("a lookup starts its computation at most once"));
    future.map(|value| Arc::new(value) as Value).boxed()
}

/// The `T` that a closure memoized.
fn value<T: Clone + 'static>(value: &Value) -> T {
    match value.downcast_ref::<T>() {
        Some(value) => value.clone(),
        None => unreachable!("a closure type always returns the same type"),
    }
}

/// The value of the memo that `lookup` found or started.
async fn settled(context: &Context, memo: MemoKey, lookup: Lookup) -> Value {
    let computation = match lookup {
        Lookup::Done(value) => return value,
        Lookup::Computing(computation) => computation,
    };

    let computed = computation.clone().await;
    // Remember the value, or forget a computation that panicked so the next call computes it again...
    context.memos().settle(memo, &computation, computed.as_ref().ok());

    computed.unwrap_or_else(|message| std::panic::resume_unwind(Box::new(message.to_string())))
}

type Computation = Shared<BoxFuture<'static, Result<Value, Arc<str>>>>;

/// A remembered value, or the computation of one. The memos hold a computation only weakly:
/// the callers waiting for it own it. A caller that stops waiting leaves it to the others,
/// and once none is left it's dropped, rather than kept alive by a context it may hold.
enum Memo {
    Computing(WeakShared<BoxFuture<'static, Result<Value, Arc<str>>>>),
    Done(Value),
}

enum Lookup {
    Computing(Computation),
    Done(Value),
}

type MemoKey = (TypeId, u128);

#[derive(Default)]
pub struct Memos(Mutex<HashMap<MemoKey, Memo>>);

impl Memos {
    /// The memo of `key`, starting its computation with `compute` when there is none.
    fn lookup(&self, key: MemoKey, compute: &mut dyn FnMut() -> BoxFuture<'static, Value>) -> Lookup {
        if let Some(found) = self.lock().get(&key).and_then(current) {
            return found;
        }

        // Start the computation outside the lock, since the closure is application code...
        let started = AssertUnwindSafe(compute())
            .catch_unwind()
            .map(|computed| computed.map_err(|panic| panic::message(&*panic).unwrap_or("it panicked").into()))
            .boxed()
            .shared();
        let memo = Memo::Computing(
            started
                .downgrade()
                .unwrap_or_else(|| unreachable!("a computation that hasn't been polled is pending")),
        );

        // Lock last so a losing computation drops after the guard...
        let mut memos = self.lock();
        if let Some(found) = memos.get(&key).and_then(current) {
            return found;
        }

        memos.insert(key, memo);
        Lookup::Computing(started)
    }

    fn settle(&self, key: MemoKey, computation: &Computation, value: Option<&Value>) {
        let found;
        let replaced = {
            let mut memos = self.lock();
            found = memos.get(&key).and_then(current);
            if !matches!(&found, Some(Lookup::Computing(active)) if active.ptr_eq(computation)) {
                return;
            }

            match value {
                Some(value) => memos.insert(key, Memo::Done(Arc::clone(value))),
                None => memos.remove(&key),
            }
        };

        // Drop values after the lock, since dropping them runs application code...
        drop((replaced, found));
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<MemoKey, Memo>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The memo's value, or its computation while a caller still waits for it.
fn current(memo: &Memo) -> Option<Lookup> {
    match memo {
        Memo::Done(value) => Some(Lookup::Done(Arc::clone(value))),
        Memo::Computing(computation) => computation.upgrade().map(Lookup::Computing),
    }
}

/// A 128-bit hash identifies each key. The
/// memos store the hash rather than the key, so keys needn't be `'static`,
/// `Eq` or `Clone`. The seeds are random, so request input can't be
/// crafted to collide.
fn hash(key: &impl Hash) -> u128 {
    static SEEDS: LazyLock<(RandomState, RandomState)> = LazyLock::new(|| (RandomState::new(), RandomState::new()));

    (u128::from(SEEDS.0.hash_one(key)) << 64) | u128::from(SEEDS.1.hash_one(key))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::context::App;

    fn context() -> Context {
        Context::new(App::empty(), None)
    }

    #[tokio::test]
    async fn places_are_memoized_separately() {
        let (first, second) = context()
            .scope(async { (once(|| async { 1 }).await, once(|| async { 2 }).await) })
            .await;

        assert_eq!((first, second), (1, 2));
    }

    #[tokio::test]
    async fn a_computation_that_panics_is_computed_again() {
        static ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

        async fn flaky() -> usize {
            once(|| async {
                let attempt = ATTEMPTS.fetch_add(1, Ordering::SeqCst);
                assert!(attempt > 0, "the first attempt failed");
                attempt
            })
            .await
        }

        let (panicked, retried) = context()
            .scope(async {
                let panicked = AssertUnwindSafe(flaky()).catch_unwind().await;
                (panicked, flaky().await)
            })
            .await;

        let message = panicked.unwrap_err();
        assert_eq!(
            message.downcast_ref::<String>().map(String::as_str),
            Some("the first attempt failed")
        );
        assert_eq!(retried, 1);
    }

    #[tokio::test]
    #[should_panic(expected = "`laravel::task::spawn` (called at crates/core/src/context/once.rs:")]
    async fn the_panic_names_where_it_was_called() {
        once_for(1, |id| async move { id }).await;
    }
}
