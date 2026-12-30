use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::fmt;
use std::ops::{Bound, RangeBounds};
use std::rc::Rc;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Match {
    Contains,
    Exact,
    Similar,
}

impl Match {
    pub(super) const fn wanted(self) -> &'static str {
        match self {
            Self::Contains => "contain",
            Self::Exact => "be exactly",
            Self::Similar => "be, with lists in any order,",
        }
    }
}

pub(super) fn difference(actual: &Value, expected: &Value, path: &str, matching: Match) -> Option<String> {
    let exact = matching != Match::Contains;

    match (actual, expected) {
        (Value::Object(actual), Value::Object(expected)) => expected
            .iter()
            .find_map(|(key, expected)| match actual.get(key) {
                Some(actual) => difference(actual, expected, &join(path, key), matching),
                None => Some(format!("`{}` is missing", join(path, key))),
            })
            .or_else(|| {
                if !exact {
                    return None;
                }
                let extra = actual.keys().find(|key| !expected.contains_key(*key))?;
                Some(format!("it has `{}` too", join(path, extra)))
            }),
        (Value::Array(items), Value::Array(expected)) => expected
            .iter()
            .enumerate()
            .find_map(|(index, expected)| {
                let path = join(path, &index.to_string());
                match items.get(index) {
                    Some(actual) => difference(actual, expected, &path, matching),
                    None => Some(format!("`{path}` is missing")),
                }
            })
            .or_else(|| {
                (exact && items.len() > expected.len()).then(|| {
                    format!(
                        "{} has {} item{}, not {}",
                        subject(path),
                        items.len(),
                        if items.len() == 1 { "" } else { "s" },
                        expected.len()
                    )
                })
            }),
        _ if actual == expected => None,
        _ => Some(format!("{} is {actual}", subject(path))),
    }
}

/// Find the path, from the root of `actual`, of the first value in `actual` that contains
/// `fragment`, as [`Match::Contains`] matches it.
pub(super) fn find_fragment(actual: &Value, fragment: &Value, path: &str) -> Option<String> {
    if difference(actual, fragment, "", Match::Contains).is_none() {
        return Some(path.to_owned());
    }

    match actual {
        Value::Object(object) => object
            .iter()
            .find_map(|(key, value)| find_fragment(value, fragment, &join(path, key))),
        Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(index, item)| find_fragment(item, fragment, &join(path, &index.to_string()))),
        _ => None,
    }
}

/// Find the first place where `actual` lacks a key that `structure` names. When `exact` is
/// true, also find a key in `actual` that `structure` doesn't name.
///
/// In `structure`, a list names keys and objects of keys, and an object names keys along with
/// the structure of their values. `null` names nothing, and the key `*` applies its structure to
/// every item.
pub(super) fn structure_difference(actual: &Value, structure: &Value, path: &str, exact: bool) -> Option<String> {
    let mut named = Vec::new();
    match structure {
        Value::Null => return None,
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(key) => named.push((key, &Value::Null)),
                    Value::Object(keys) => named.extend(keys),
                    other => panic!("a JSON structure lists keys and objects of keys, not {other}"),
                }
            }
        }
        Value::Object(keys) => named.extend(keys),
        other => panic!("a JSON structure is a list or an object of keys, not {other}"),
    }

    for &(key, nested) in &named {
        if key == "*" {
            let Some(items) = entries(actual) else {
                return Some(format!("{} is {actual}, not a list or object", subject(path)));
            };
            if let Some(difference) = items
                .into_iter()
                .find_map(|(index, item)| structure_difference(item, nested, &join(path, &index), exact))
            {
                return Some(difference);
            }
            continue;
        }

        let Value::Object(object) = actual else {
            return Some(format!("{} is {actual}, not an object with `{key}`", subject(path)));
        };
        let Some(value) = object.get(key) else {
            return Some(format!("`{}` is missing", join(path, key)));
        };
        if let Some(difference) = structure_difference(value, nested, &join(path, key), exact) {
            return Some(difference);
        }
    }

    if !exact || named.iter().any(|(key, _)| *key == "*") {
        return None;
    }
    let Value::Object(object) = actual else {
        return None;
    };
    let extra = object.keys().find(|key| named.iter().all(|(named, _)| named != key))?;

    Some(format!("it has `{}` too", join(path, extra)))
}

/// Join `key` onto the dot-notation `path`, where an empty `path` is the root.
fn join(path: &str, key: &str) -> String {
    match (path.is_empty(), key.is_empty()) {
        (true, _) => key.to_owned(),
        (_, true) => path.to_owned(),
        _ => format!("{path}.{key}"),
    }
}

/// How a failure message names the value at the dot-notation `path`.
pub(super) fn subject(path: &str) -> String {
    if path.is_empty() {
        "the JSON".to_owned()
    } else {
        format!("`{path}`")
    }
}

pub(super) fn item_count(value: &Value) -> Option<usize> {
    match value {
        Value::Array(items) => Some(items.len()),
        Value::Object(object) => Some(object.len()),
        _ => None,
    }
}

/// The keys and items of a list or object, where a list's keys are its indexes, or `None` for
/// any other value.
fn entries(value: &Value) -> Option<Vec<(String, &Value)>> {
    match value {
        Value::Array(items) => Some(
            items
                .iter()
                .enumerate()
                .map(|(index, item)| (index.to_string(), item))
                .collect(),
        ),
        Value::Object(object) => Some(object.iter().map(|(key, item)| (key.clone(), item)).collect()),
        _ => None,
    }
}

/// Why `value` fails `check`, completing "expected .. to": it doesn't read as a `T`, or the check
/// rejects it. Returns `None` when the value passes.
pub(super) fn rejection<T: DeserializeOwned>(value: &Value, check: impl FnOnce(T) -> bool) -> Option<String> {
    match serde_json::from_value(value.clone()) {
        Ok(read) => (!check(read)).then(|| format!("pass the check, but it's {value}")),
        Err(error) => Some(format!(
            "read as `{}`, but it's {value}: {error}",
            std::any::type_name::<T>()
        )),
    }
}

#[track_caller]
pub(super) fn to_json(expected: impl Serialize) -> Value {
    serde_json::to_value(expected).expect("the expected value should serialize")
}

#[track_caller]
pub(super) fn fail(json: &Value, outline: &str, message: fmt::Arguments<'_>) -> ! {
    panic!("{message}:\n{}\n\n{outline}", pretty(json))
}

pub(super) fn sorted(value: &Value) -> Value {
    match value {
        Value::Array(items) => {
            let mut items: Vec<Value> = items.iter().map(sorted).collect();
            items.sort_by_cached_key(Value::to_string);

            Value::Array(items)
        }
        Value::Object(object) => {
            let mut entries: Vec<(&String, &Value)> = object.iter().collect();
            entries.sort_by_key(|(key, _)| *key);

            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, value)| (key.clone(), sorted(value)))
                    .collect(),
            )
        }
        _ => value.clone(),
    }
}

/// The value at a dot-notation path inside `value`, where an empty path is `value` itself.
pub(super) fn descend<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        return Some(value);
    }

    path.split('.').try_fold(value, |value, segment| match value {
        Value::Object(object) => object.get(segment),
        Value::Array(items) => segment.parse::<usize>().ok().and_then(|index| items.get(index)),
        _ => None,
    })
}

/// The value at a dot-notation key, whose first segment `entry` reads from a map of names.
pub(super) fn lookup<'a>(key: &str, entry: impl FnOnce(&str) -> Option<&'a Value>) -> Option<&'a Value> {
    let (first, rest) = key.split_once('.').unwrap_or((key, ""));

    descend(entry(first)?, rest)
}

pub(super) fn pretty(value: &impl Serialize) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

/// JSON under test, which [`TestResponse::assert_json_matches`](super::TestResponse::assert_json_matches)
/// passes to its closure.
///
/// Each assertion returns the JSON, so assertions chain. When an assertion fails, it panics with
/// a message that says what it expected and shows the JSON.
///
/// Paths use dot notation, such as `data.0.name`, where list items are numbered from `0`. Inside
/// a [`scope`](Self::scope), paths start at the scoped value, and the empty path `""` is the
/// scoped value itself. Each closure must assert on every key of the object or list it scopes,
/// or call [`etc`](Self::etc) to allow the keys it doesn't check.
///
/// ```no_run
/// # use laravel::testing::MakesHttpRequests;
/// # async fn test(app: laravel::Application) {
/// app.get("/api/users").await.assert_json_matches(|json| {
///     json.has_count("data", 2)
///         .first("data", |user| user.equals("name", "Taylor").missing("password").etc())
///         .each("data", |user| user.satisfies("id", |id: u64| id > 0).etc())
///         .scope("meta", |meta| meta.equals("total", 2))
/// });
/// # }
/// ```
pub struct AssertableJson {
    json: Rc<Value>,
    outline: Rc<str>,
    scope: Scope,
}

/// The value that a closure asserts on, and the keys of that value the closure has checked.
struct Scope {
    path: String,
    interacted: RefCell<BTreeSet<String>>,
    etc: Cell<bool>,
}

impl AssertableJson {
    /// Run `assertions` on a response's JSON. The closure must assert on every key or item at the
    /// root, or call [`etc`](Self::etc).
    #[track_caller]
    pub(super) fn assert_root(json: Value, outline: String, assertions: impl for<'a> FnOnce(&'a Self) -> &'a Self) {
        let root = Self {
            json: Rc::new(json),
            outline: outline.into(),
            scope: Scope::at(String::new()),
        };

        assertions(&root);

        root.assert_interacted();
    }

    /// The value at the path, or `None` when the path has no value.
    ///
    /// Reading a value counts as asserting on it, so the closure doesn't need
    /// [`etc`](Self::etc) to allow that key.
    pub fn prop(&self, path: &str) -> Option<&Value> {
        if let Some(key) = path.split('.').next().filter(|key| !key.is_empty()) {
            self.scope.interacted.borrow_mut().insert(key.to_owned());
        }

        descend(&self.json, &self.full_path(path))
    }

    #[track_caller]
    fn expect_prop(&self, path: &str) -> &Value {
        match self.prop(path) {
            Some(value) => value,
            None => self.fail(format_args!("expected the JSON to have `{}`", self.full_path(path))),
        }
    }

    fn full_path(&self, path: &str) -> String {
        join(&self.scope.path, path)
    }

    fn subject(&self, path: &str) -> String {
        subject(&self.full_path(path))
    }

    #[track_caller]
    fn fail(&self, message: fmt::Arguments<'_>) -> ! {
        fail(&self.json, &self.outline, message)
    }

    /// Assert that the path has a value, which may be `null`.
    ///
    /// # Panics
    ///
    /// Panics when the assertion fails.
    #[track_caller]
    pub fn has(&self, path: &str) -> &Self {
        self.expect_prop(path);
        self
    }

    /// Assert that at least one of the paths has a value.
    ///
    /// # Panics
    ///
    /// Panics when the assertion fails.
    #[track_caller]
    pub fn has_any(&self, paths: &[&str]) -> &Self {
        // Read every path, not only up to the first found, so each counts as asserted on...
        let found = paths.iter().filter(|path| self.prop(path).is_some()).count();
        if found == 0 {
            let paths: Vec<String> = paths.iter().map(|path| format!("`{}`", self.full_path(path))).collect();
            self.fail(format_args!("expected the JSON to have one of {}", paths.join(", ")));
        }
        self
    }

    /// Assert that the value at the path is a list or object with the given number of items.
    ///
    /// # Panics
    ///
    /// Panics when the assertion fails.
    #[track_caller]
    pub fn has_count(&self, path: &str, count: usize) -> &Self {
        self.has_count_in(path, count..=count)
    }

    /// Assert that the value at the path is a list or object whose number of items is in the
    /// range, such as `1..=3`.
    ///
    /// # Panics
    ///
    /// Panics when the assertion fails.
    #[track_caller]
    pub fn has_count_in(&self, path: &str, counts: impl RangeBounds<usize> + fmt::Debug) -> &Self {
        let actual = item_count(self.expect_collection(path)).expect("a list or object has a length");
        if !counts.contains(&actual) {
            let expected = match (counts.start_bound(), counts.end_bound()) {
                (Bound::Included(start), Bound::Included(end)) if start == end => start.to_string(),
                _ => format!("{counts:?}"),
            };
            self.fail(format_args!(
                "expected {} to have {expected} items, but it has {actual}",
                self.subject(path)
            ));
        }
        self
    }

    #[track_caller]
    fn expect_collection(&self, path: &str) -> &Value {
        let value = self.expect_prop(path);
        if value.is_array() || value.is_object() {
            value
        } else {
            self.fail(format_args!(
                "expected {} to be a list or object, but it's {value}",
                self.subject(path)
            ))
        }
    }

    /// Assert that the path has no value. A `null` is a value.
    ///
    /// # Panics
    ///
    /// Panics when the assertion fails.
    #[track_caller]
    pub fn missing(&self, path: &str) -> &Self {
        if let Some(value) = self.prop(path) {
            self.fail(format_args!(
                "expected the JSON to have no `{}`, but it's {value}",
                self.full_path(path)
            ));
        }
        self
    }

    /// Assert that the value at the path equals the given value.
    ///
    /// Objects match with their keys in any order. Lists must have their items in the same order.
    ///
    /// # Panics
    ///
    /// Panics when the assertion fails, or the expected value can't be serialized.
    #[track_caller]
    pub fn equals(&self, path: &str, expected: impl Serialize) -> &Self {
        let expected = to_json(expected);
        let actual = self.expect_prop(path);

        if actual != &expected {
            self.fail(format_args!(
                "expected {} to be {expected}, but it's {actual}",
                self.subject(path)
            ));
        }
        self
    }

    /// Assert that the value at the path reads as a `T` that passes the check.
    ///
    /// Name the type in the closure, as in `|age: u32| age >= 18`. To assert only the type,
    /// return `true`, as in `|_: Option<String>| true`.
    ///
    /// # Panics
    ///
    /// Panics when the path has no value, the value doesn't read as a `T`, or the check fails.
    #[track_caller]
    pub fn satisfies<T: DeserializeOwned>(&self, path: &str, check: impl FnOnce(T) -> bool) -> &Self {
        if let Some(rejection) = rejection(self.expect_prop(path), check) {
            self.fail(format_args!("expected {} to {rejection}", self.subject(path)));
        }
        self
    }

    /// Assert that the list or object at the path has an item equal to the given value.
    ///
    /// # Panics
    ///
    /// Panics when the assertion fails, or the expected value can't be serialized.
    #[track_caller]
    pub fn contains(&self, path: &str, item: impl Serialize) -> &Self {
        let item = to_json(item);
        let found = match self.expect_collection(path) {
            Value::Array(items) => items.contains(&item),
            Value::Object(object) => object.values().any(|value| value == &item),
            _ => unreachable!("expect_collection returns a list or object"),
        };

        if !found {
            self.fail(format_args!("expected {} to contain {item}", self.subject(path)));
        }
        self
    }

    /// Assert on the object or list at the path, in a closure whose paths start there.
    ///
    /// The closure must assert on every key in the scope, or call [`etc`](Self::etc) to allow
    /// the keys it doesn't check.
    ///
    /// # Panics
    ///
    /// Panics when the assertion fails.
    #[track_caller]
    pub fn scope(&self, path: &str, assertions: impl for<'a> FnOnce(&'a Self) -> &'a Self) -> &Self {
        self.assert_scoped(path, assertions);
        self
    }

    /// Assert on the first item of the list or object at the path, in a closure that works as
    /// it does with [`scope`](Self::scope).
    ///
    /// # Panics
    ///
    /// Panics when the assertion fails.
    #[track_caller]
    pub fn first(&self, path: &str, assertions: impl for<'a> FnOnce(&'a Self) -> &'a Self) -> &Self {
        let first = match self.expect_collection(path) {
            Value::Array(items) if !items.is_empty() => Some("0"),
            Value::Object(object) => object.keys().next().map(String::as_str),
            _ => None,
        };
        let Some(first) = first else {
            self.fail(format_args!("expected {} to have an item", self.subject(path)));
        };

        let next = join(path, first);
        self.assert_scoped(&next, assertions);
        self
    }

    /// Assert on each item of the list or object at the path, in a closure that works as it does
    /// with [`scope`](Self::scope).
    ///
    /// # Panics
    ///
    /// Panics when the assertion fails.
    #[track_caller]
    pub fn each(&self, path: &str, mut assertions: impl for<'a> FnMut(&'a Self) -> &'a Self) -> &Self {
        let items = entries(self.expect_collection(path)).expect("a list or object has entries");
        if items.is_empty() {
            self.fail(format_args!("expected {} to have an item", self.subject(path)));
        }

        for (key, _) in items {
            self.assert_scoped(&join(path, &key), &mut assertions);
        }
        self
    }

    /// Allow the keys in this scope that the closure doesn't assert on.
    pub fn etc(&self) -> &Self {
        self.scope.etc.set(true);
        self
    }

    #[track_caller]
    fn assert_scoped(&self, path: &str, assertions: impl for<'a> FnOnce(&'a Self) -> &'a Self) {
        self.expect_collection(path);
        let scoped = Self {
            json: Rc::clone(&self.json),
            outline: Rc::clone(&self.outline),
            scope: Scope::at(self.full_path(path)),
        };

        assertions(&scoped);

        scoped.assert_interacted();
    }

    /// Assert that the closure asserted on every key of the scoped value, unless it called `etc`.
    #[track_caller]
    fn assert_interacted(&self) {
        if self.scope.etc.get() {
            return;
        }
        let entries = descend(&self.json, &self.scope.path).and_then(entries);
        let interacted = self.scope.interacted.borrow();
        let unexpected: Vec<String> = entries
            .unwrap_or_default()
            .into_iter()
            .filter(|(key, _)| !interacted.contains(key))
            .map(|(key, _)| format!("`{}`", self.full_path(&key)))
            .collect();

        if !unexpected.is_empty() {
            self.fail(format_args!(
                "unexpected keys in {}: {}. Assert on them, or call `etc()` to allow them",
                self.subject(""),
                unexpected.join(", ")
            ));
        }
    }
}

impl Scope {
    fn at(path: String) -> Self {
        Self {
            path,
            interacted: RefCell::default(),
            etc: Cell::new(false),
        }
    }
}

impl fmt::Debug for AssertableJson {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AssertableJson")
            .field("path", &self.scope.path)
            .field("json", &descend(&self.json, &self.scope.path))
            .finish()
    }
}
