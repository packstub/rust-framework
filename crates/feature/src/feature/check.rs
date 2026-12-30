//! The one read path and the one write path that every feature function uses.

use std::any::Any;
use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value as Json};

use super::sealed::Sealed;
use super::store::Store;
use super::{__Registration, Erased, Feature, HasFeatures, ScopeKey};
use crate::context::{Context, Internals};
use crate::error::Result;

/// The values one context read or resolved, by feature and scope, so a request sees one value
/// per feature and scope, and checks it once. Holds stored values only, because fakes and `before`
/// hooks apply on every check.
#[derive(Debug, Default)]
pub struct Memos(Mutex<HashMap<Cow<'static, str>, HashMap<ScopeKey, Json>>>);

impl Memos {
    fn values(&self) -> MutexGuard<'_, HashMap<Cow<'static, str>, HashMap<ScopeKey, Json>>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get(&self, feature: &str, scope: &ScopeKey) -> Option<Json> {
        self.values().get(feature)?.get(scope).cloned()
    }

    /// Keep the value unless the context already has one, and return the one it had.
    fn remember(&self, feature: impl Into<Cow<'static, str>>, scope: ScopeKey, value: Json) -> Option<Json> {
        match self.values().entry(feature.into()).or_default().entry(scope) {
            Entry::Occupied(earlier) => Some(earlier.get().clone()),
            Entry::Vacant(entry) => {
                entry.insert(value);
                None
            }
        }
    }

    fn put(&self, feature: impl Into<Cow<'static, str>>, scope: ScopeKey, value: Json) {
        self.values().entry(feature.into()).or_default().insert(scope, value);
    }

    fn forget(&self, feature: &str, scope: &ScopeKey) {
        if let Some(scopes) = self.values().get_mut(feature) {
            scopes.remove(scope);
        }
    }

    fn forget_feature(&self, feature: &str) {
        self.values().remove(feature);
    }
}

/// `feature::fake` and `feature::fake_using` fakes, by feature, for every context of one
/// application.
#[derive(Debug, Default)]
pub struct Fakes(Mutex<HashMap<&'static str, Fake>>);

#[derive(Clone)]
pub(super) enum Fake {
    Value(Json),
    /// A [`Using`] of the feature with this name.
    Using(Arc<dyn Any + Send + Sync>),
}

/// The closure `feature::fake_using` keeps for the feature `F`.
pub(super) type Using<F> = Box<dyn for<'a> Fn(<F as Feature>::__Input<'a>) -> <F as Feature>::Value + Send + Sync>;

impl fmt::Debug for Fake {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Value(value) => f.debug_tuple("Value").field(value).finish(),
            Self::Using(_) => f.write_str("Using(..)"),
        }
    }
}

impl Fakes {
    pub(super) fn insert(&self, feature: &'static str, fake: Fake) {
        let earlier = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(feature, fake);
        drop(earlier);
    }

    fn get(&self, feature: &'static str) -> Option<Fake> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(feature)
            .cloned()
    }
}

/// What a check found before reading the store.
pub(crate) enum Lookup<V> {
    /// A fake, the `before` hook, the guest rule, or this context's memo decided the value.
    Decided(V),
    /// The value is in the store under this key, or the feature's function resolves it.
    Missing(ScopeKey),
}

impl<V> fmt::Debug for Lookup<V> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Lookup").finish_non_exhaustive()
    }
}

/// The feature's value for a scope, or for a guest when `scope` is `None`. In order: a fake, the
/// `before` hook, the guest rule, this context's memo, the store, and finally the feature's
/// function, whose value is stored.
pub(super) async fn value<F: Feature>(scope: Option<&F::Scope>) -> Result<F::Value> {
    let context = Context::expect("laravel::feature");
    let key = match lookup::<F>(&context, scope) {
        Lookup::Decided(value) => return Ok(value),
        Lookup::Missing(key) => key,
    };

    let store = crate::resolve::<Store>().await?;
    let stored = store
        .get_many(&[F::NAME], std::slice::from_ref(&key))
        .await?
        .remove(&(F::NAME.to_owned(), key.clone()));

    settle::<F>(&context, &store, scope, key, stored).await
}

/// The values of these features, by stored name, as JSON, reading every value the context
/// doesn't decide with one store query. Each feature checks as [`value`] does, in order of
/// stored name.
pub(super) async fn values<'s>(
    features: impl IntoIterator<Item = (&'static __Registration, Erased<'s>)>,
    externals: Vec<(String, ScopeKey)>,
) -> Result<Map<String, Json>> {
    let context = Context::expect("laravel::feature");
    let mut features: Vec<_> = features.into_iter().collect();
    features.sort_unstable_by_key(|(feature, _)| feature.name);

    let mut values = Map::new();
    let mut missing = Vec::new();
    for (feature, scope) in features {
        match (feature.lookup)(&context, scope)? {
            Lookup::Decided(json) => {
                values.insert(feature.name.to_owned(), json);
            }
            Lookup::Missing(key) => missing.push((feature, scope, key)),
        }
    }

    let mut missing_externals = Vec::new();
    for (name, key) in externals {
        match context.local::<Memos>().get(&name, &key) {
            Some(json) => {
                values.insert(name, json);
            }
            None => missing_externals.push((name, key)),
        }
    }

    if !missing.is_empty() || !missing_externals.is_empty() {
        let store = crate::resolve::<Store>().await?;
        let mut names: Vec<&str> = missing
            .iter()
            .map(|(feature, _, _)| feature.name)
            .chain(missing_externals.iter().map(|(name, _)| name.as_str()))
            .collect();
        names.sort_unstable();
        names.dedup();
        let mut keys: Vec<ScopeKey> = missing
            .iter()
            .map(|(_, _, key)| key.clone())
            .chain(missing_externals.iter().map(|(_, key)| key.clone()))
            .collect();
        keys.sort_unstable();
        keys.dedup();
        let mut stored = store.get_many(&names, &keys).await?;
        for (feature, scope, key) in missing {
            let stored = stored.remove(&(feature.name.to_owned(), key.clone()));
            let value = (feature.settle)(&context, &store, scope, key, stored).await?;
            values.insert(feature.name.to_owned(), value);
        }
        for (name, key) in missing_externals {
            let stored = stored.remove(&(name.clone(), key.clone()));
            let value = settle_external(&context, name.clone(), key, stored);
            values.insert(name, value);
        }
    }
    values.sort_keys();

    Ok(values)
}

/// Store and resolve the feature's values for every scope this context hasn't checked yet.
pub(super) async fn load<'s, F: Feature>(scopes: impl IntoIterator<Item = &'s F::Scope>) -> Result<()> {
    let context = Context::expect("laravel::feature::load()");
    let mut seen = HashSet::new();
    let mut missing = Vec::new();
    for scope in scopes {
        if let Lookup::Missing(key) = lookup::<F>(&context, Some(scope))
            && seen.insert(key.clone())
        {
            missing.push((scope, key));
        }
    }
    if missing.is_empty() {
        return Ok(());
    }

    let store = crate::resolve::<Store>().await?;
    let keys: Vec<ScopeKey> = missing.iter().map(|(_, key)| key.clone()).collect();
    let mut stored = store.get_many(&[F::NAME], &keys).await?;
    for (scope, key) in missing {
        let stored = stored.remove(&(F::NAME.to_owned(), key.clone()));
        settle::<F>(&context, &store, Some(scope), key, stored).await?;
    }

    Ok(())
}

/// Decide the value without the store, from a fake, the `before` hook, the guest rule, or this
/// context's memo, in that order.
pub(super) fn lookup<F: Feature>(context: &Context, scope: Option<&F::Scope>) -> Lookup<F::Value> {
    match context.part::<Fakes>().get(F::NAME) {
        Some(Fake::Value(json)) => {
            if let Some(value) = F::Value::from_json(&json) {
                return Lookup::Decided(value);
            }
        }
        Some(Fake::Using(using)) => {
            let using = using
                .downcast_ref::<Using<F>>()
                .expect("a feature's fake closure takes the feature's own input");
            return Lookup::Decided(F::__input(scope).map_or_else(F::Value::inactive, using));
        }
        None => {}
    }
    if let Some(value) = F::__before(scope) {
        return Lookup::Decided(value);
    }
    if F::__resolve(scope).is_none() {
        return Lookup::Decided(F::Value::inactive());
    }

    let key = key_of(scope);
    match context
        .local::<Memos>()
        .get(F::NAME, &key)
        .as_ref()
        .and_then(F::Value::from_json)
    {
        Some(value) => Lookup::Decided(value),
        None => Lookup::Missing(key),
    }
}

/// Use the stored value when it decodes, or resolve and store a new one. When another
/// check stores its value first, that value wins.
pub(super) async fn settle<F: Feature>(
    context: &Context,
    store: &Store,
    scope: Option<&F::Scope>,
    key: ScopeKey,
    stored: Option<String>,
) -> Result<F::Value> {
    if let Some((value, json)) = stored.as_deref().and_then(decode::<F::Value>) {
        return Ok(publish(context, F::NAME, key, value, json));
    }
    let Some(resolver) = F::__resolve(scope) else {
        return Ok(F::Value::inactive());
    };

    let value = resolver.await?;
    let json = value.to_json()?;
    let text = json.to_string();
    if stored.is_none() {
        let Some(earlier) = store.add(F::NAME, &key, &text).await? else {
            return Ok(publish(context, F::NAME, key, value, json));
        };
        if let Some((value, json)) = decode::<F::Value>(&earlier) {
            return Ok(publish(context, F::NAME, key, value, json));
        }
    }

    tracing::warn!(feature = F::NAME, scope = %key, "A stored feature value no longer decodes, so it was resolved again");
    store.set(F::NAME, &key, &text).await?;

    Ok(publish(context, F::NAME, key, value, json))
}

/// Memoize the value, unless a concurrent check in this context got there first.
fn publish<V: Sealed>(context: &Context, feature: &'static str, key: ScopeKey, value: V, json: Json) -> V {
    context
        .local::<Memos>()
        .remember(feature, key, json)
        .and_then(|earlier| V::from_json(&earlier))
        .unwrap_or(value)
}

/// Store `Some(value)`, or delete the stored value, for a scope.
pub(super) async fn write<F: Feature>(scope: Option<&F::Scope>, value: Option<F::Value>) -> Result<()> {
    if scope.is_none() && F::__resolve(None).is_none() {
        return Err(crate::error::fail(format!(
            "can't change the `{}` feature for a guest, since it doesn't run for guests",
            F::NAME
        )));
    }

    write_json(F::NAME, key_of(scope), value.as_ref().map(Sealed::to_json).transpose()?).await
}

/// Store `Some(value)` over every stored value of the feature, or delete them all.
pub(super) async fn write_everyone<F: Feature>(value: Option<F::Value>) -> Result<()> {
    write_everyone_json(F::NAME, value.as_ref().map(Sealed::to_json).transpose()?).await
}

/// Store `Some(json)`, or delete the stored value, of a feature or an external flag for a scope.
pub(super) async fn write_json(name: &str, key: ScopeKey, value: Option<Json>) -> Result<()> {
    let context = Context::expect("laravel::feature");
    let store = crate::resolve::<Store>().await?;
    match value {
        Some(json) => {
            store.set(name, &key, &json.to_string()).await?;
            context.local::<Memos>().put(name.to_owned(), key, json);
        }
        None => {
            store.forget(name, &key).await?;
            context.local::<Memos>().forget(name, &key);
        }
    }

    Ok(())
}

/// Store `Some(json)` over every stored value of a feature or an external flag, or delete them all.
pub(super) async fn write_everyone_json(name: &str, value: Option<Json>) -> Result<()> {
    let context = Context::expect("laravel::feature::everyone()");
    let store = crate::resolve::<Store>().await?;
    match value {
        Some(json) => store.update_all(name, &json.to_string()).await?,
        None => store.purge(&[name]).await?,
    }
    context.local::<Memos>().forget_feature(name);

    Ok(())
}

/// An external flag's value: this context's memo, or the stored value, or `false` when the store
/// has none. The application never decides one, so nothing is stored.
fn settle_external(context: &Context, name: String, key: ScopeKey, stored: Option<String>) -> Json {
    let json = stored
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Json::Bool(false));

    context
        .local::<Memos>()
        .remember(name, key, json.clone())
        .unwrap_or(json)
}

/// The external flags the store defines for these scopes, which the code doesn't define.
pub(super) async fn externals(keys: &[ScopeKey]) -> Result<Vec<(String, ScopeKey)>> {
    let store = crate::resolve::<Store>().await?;
    let mut externals = Vec::new();
    for key in keys {
        for name in store.defined_for(key).await? {
            if super::find(&name).is_none() {
                externals.push((name, key.clone()));
            }
        }
    }

    Ok(externals)
}

pub(super) fn key_of<S: HasFeatures>(scope: Option<&S>) -> ScopeKey {
    scope.map_or_else(ScopeKey::guest, HasFeatures::feature_key)
}

fn decode<V: Sealed>(stored: &str) -> Option<(V, Json)> {
    let json: Json = serde_json::from_str(stored).ok()?;

    Some((V::from_json(&json)?, json))
}
