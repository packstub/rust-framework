//! Relation fields, which hold the related models that a query loaded into a model.
//!
//! A relation field also holds the values that a query computed from the related rows, such as
//! their count.

use std::any::type_name;
use std::borrow::Cow;
use std::fmt;
use std::ops::{Deref, DerefMut};

use serde::de::{DeserializeOwned, IgnoredAny, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::aggregate::{Function, Numeric, Ordered};
use super::join_row::JoinItem;
use super::{Column, Model};
use crate::Result;

/// A relation field type, which eager loading fills with the related models it found.
#[doc(hidden)]
pub trait Slot<N>: Send + Sync + 'static {
    /// Whether the field holds one model, as `BelongsTo` and `HasOne` do, rather than a list of
    /// models.
    const HOLDS_ONE: bool = false;

    /// The join row that the field holds with each related model, or `()`.
    type Join: JoinItem<N>;

    /// Fills the field with `related`, the related models of one parent with their join rows, in
    /// the query's order.
    ///
    /// # Errors
    ///
    /// Returns an error when a relation that must have a row found none.
    fn fill(&mut self, related: Vec<(N, Self::Join)>, relation: &'static str) -> Result<()>;

    /// Returns the related models the field holds, or `None` when the relation isn't loaded.
    fn loaded_mut(&mut self) -> Option<Vec<&mut N>>;

    /// Returns the values that queries computed from the related rows.
    fn aggregates(&self) -> &Aggregates;

    fn aggregates_mut(&mut self) -> &mut Aggregates;
}

#[track_caller]
#[cold]
pub(super) fn not_loaded(relation: &str, field: &str) -> ! {
    if relation.is_empty() {
        panic!("this `{field}` isn't loaded; add `.with(..)` for its relation to the query")
    }
    panic!("{relation} isn't loaded; add `.with({relation})` to the query")
}

/// The values that `with_count`, `with_exists`, `with_sum`, `with_max`, `with_min`, and
/// `with_avg` computed from one parent's related rows, without loading them.
#[doc(hidden)]
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Aggregates {
    pub(super) count: Option<u64>,
    pub(super) exists: Option<bool>,
    /// Each function's value over a column of the related rows, keyed by the column's name. The
    /// values are stored as JSON so they serialize, deserialize, and compare without their types.
    values: Vec<(Function, String, serde_json::Value)>,
}

impl Aggregates {
    pub(super) const NONE: Self = Self {
        count: None,
        exists: None,
        values: Vec::new(),
    };

    fn is_empty(&self) -> bool {
        self.count.is_none() && self.exists.is_none() && self.values.is_empty()
    }

    pub(super) fn value(&self, function: Function, column: &str) -> Option<&serde_json::Value> {
        self.values
            .iter()
            .find(|(held, name, _)| *held == function && name == column)
            .map(|(_, _, value)| value)
    }

    pub(super) fn set_value(&mut self, function: Function, column: &str, value: serde_json::Value) {
        match self
            .values
            .iter_mut()
            .find(|(held, name, _)| *held == function && name == column)
        {
            Some((_, _, held)) => *held = value,
            None => self.values.push((function, column.to_owned(), value)),
        }
    }

    /// Returns the count, for a field that holds `loaded` related models when it's loaded.
    #[track_caller]
    fn count(&self, loaded: Option<usize>, relation: &str, field: &str) -> u64 {
        match (self.count, loaded) {
            (Some(count), _) => count,
            (None, Some(loaded)) => loaded as u64,
            (None, None) if relation.is_empty() => {
                panic!("this `{field}` isn't counted; add `.with_count(..)` for its relation to the query")
            }
            (None, None) => panic!("{relation} isn't counted; add `.with_count({relation})` to the query"),
        }
    }

    /// Returns whether a related row exists, for a field that holds `loaded` related models when
    /// it's loaded.
    #[track_caller]
    fn exists(&self, loaded: Option<usize>, relation: &str, field: &str) -> bool {
        match (self.exists, self.count, loaded) {
            (Some(exists), ..) => exists,
            (None, Some(count), _) => count > 0,
            (None, None, Some(loaded)) => loaded > 0,
            (None, None, None) if relation.is_empty() => {
                panic!("this `{field}` holds no `exists`; add `.with_exists(..)` for its relation to the query")
            }
            (None, None, None) => panic!("{relation} holds no `exists`; add `.with_exists({relation})` to the query"),
        }
    }

    /// Returns the value of `function` over `column`, as `V`.
    #[track_caller]
    fn read<C, T, V: DeserializeOwned>(
        &self,
        function: Function,
        column: Column<C, T>,
        relation: &str,
        field: &str,
    ) -> V {
        let name = column.name();
        let Some(value) = self.value(function, name) else {
            let model = type_name::<C>().rsplit("::").next().unwrap_or_default();
            let (method, of) = (function.method(), function.name());
            if relation.is_empty() {
                panic!(
                    "this `{field}` holds no {of} of `{name}`; add `.{method}(..)` for its relation and \
                     `{model}::{name}` to the query"
                )
            }
            panic!("{relation} holds no {of} of `{name}`; add `.{method}({relation}, {model}::{name})` to the query")
        };
        serde_json::from_value(value.clone()).unwrap_or_else(|error| {
            panic!(
                "the {} of `{name}` doesn't read as a `{}`: {error}",
                function.name(),
                type_name::<V>()
            )
        })
    }
}

/// A serde `rename_all` rule, applied to snake_case field names. A relation field's keys follow
/// the rule.
#[doc(hidden)]
#[derive(Clone, Copy, Debug)]
pub enum SerdeRename {
    None,
    Upper,
    Pascal,
    Camel,
    Kebab,
    ScreamingKebab,
}

impl SerdeRename {
    /// Renames `key`, a snake_case name, with the rule.
    fn apply(self, key: &str) -> Cow<'_, str> {
        match self {
            Self::None => Cow::Borrowed(key),
            Self::Upper => Cow::Owned(key.to_ascii_uppercase()),
            Self::Pascal | Self::Camel => {
                let mut renamed = String::with_capacity(key.len());
                let mut capitalize = matches!(self, Self::Pascal);
                for character in key.chars() {
                    if character == '_' {
                        capitalize = true;
                    } else if capitalize {
                        renamed.push(character.to_ascii_uppercase());
                        capitalize = false;
                    } else {
                        renamed.push(character);
                    }
                }
                Cow::Owned(renamed)
            }
            Self::Kebab => Cow::Owned(key.replace('_', "-")),
            Self::ScreamingKebab => Cow::Owned(key.to_ascii_uppercase().replace('_', "-")),
        }
    }

    /// Returns the snake_case name that the rule renamed into `renamed`.
    fn revert(self, renamed: &str) -> String {
        match self {
            Self::None => renamed.to_owned(),
            Self::Upper => renamed.to_ascii_lowercase(),
            Self::Pascal | Self::Camel => {
                let mut name = String::with_capacity(renamed.len() + 4);
                for character in renamed.chars() {
                    if character.is_ascii_uppercase() && !name.is_empty() {
                        name.push('_');
                    }
                    name.push(character.to_ascii_lowercase());
                }
                name
            }
            Self::Kebab | Self::ScreamingKebab => renamed.to_ascii_lowercase().replace('-', "_"),
        }
    }
}

/// The keys of a relation field's entries in its model's map.
///
/// Each key starts with the field's name, such as `posts`, renamed with the model's `rename_all`
/// rule.
#[doc(hidden)]
#[derive(Debug)]
pub struct RelationKeys {
    pub field: &'static str,
    pub rename: SerdeRename,
}

impl RelationKeys {
    /// Returns the key made of the field's name followed by `suffix`, such as `posts_count`.
    fn key(&self, suffix: &str) -> Cow<'static, str> {
        if suffix.is_empty() {
            return self.rename.apply(self.field);
        }
        Cow::Owned(self.rename.apply(&format!("{}{suffix}", self.field)).into_owned())
    }
}

/// Writes a relation field into its model's map.
///
/// The loaded value goes under the field's name, such as `posts`. The values that queries
/// computed from the related rows go under `posts_count`, `posts_exists`, and keys such as
/// `posts_sum_votes`. The map leaves out any value that the field doesn't hold.
pub(super) fn serialize_entries<S: Serializer, V: Serialize + ?Sized>(
    serializer: S,
    keys: &RelationKeys,
    value: Option<&V>,
    aggregates: &Aggregates,
) -> std::result::Result<S::Ok, S::Error> {
    let mut map = serializer.serialize_map(None)?;
    if let Some(value) = value {
        map.serialize_entry(&keys.key(""), value)?;
    }
    if let Some(count) = aggregates.count {
        map.serialize_entry(&keys.key("_count"), &count)?;
    }
    if let Some(exists) = aggregates.exists {
        map.serialize_entry(&keys.key("_exists"), &exists)?;
    }
    for (function, column, value) in &aggregates.values {
        map.serialize_entry(&keys.key(&format!("_{}_{column}", function.name())), value)?;
    }
    map.end()
}

/// Reads the entries that [`serialize_entries`] writes from a model's map.
pub(super) fn deserialize_entries<'de, D: Deserializer<'de>, V: Deserialize<'de>>(
    deserializer: D,
    keys: &'static RelationKeys,
) -> std::result::Result<(Option<V>, Aggregates), D::Error> {
    struct Entries<V> {
        keys: &'static RelationKeys,
        value: std::marker::PhantomData<V>,
    }

    impl<'de, V: Deserialize<'de>> Visitor<'de> for Entries<V> {
        type Value = (Option<V>, Aggregates);

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "a map with `{}` or `{}`",
                self.keys.key(""),
                self.keys.key("_count")
            )
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Self::Value, A::Error> {
            let [field, count, exists] = ["", "_count", "_exists"].map(|suffix| self.keys.key(suffix));
            let prefixes = Function::ALL.map(|function| (function, self.keys.key(&format!("_{}_", function.name()))));
            let (mut value, mut aggregates) = (None, Aggregates::default());
            while let Some(key) = map.next_key::<String>()? {
                if key == field {
                    value = Some(map.next_value()?);
                } else if key == count {
                    aggregates.count = Some(map.next_value()?);
                } else if key == exists {
                    aggregates.exists = Some(map.next_value()?);
                } else if let Some((function, column)) = prefixes.iter().find_map(|(function, prefix)| {
                    key.strip_prefix(&**prefix)
                        .filter(|column| !column.is_empty())
                        .map(|column| (*function, column))
                }) {
                    let column = self.keys.rename.revert(column);
                    aggregates.set_value(function, &column, map.next_value()?);
                } else {
                    map.next_value::<IgnoredAny>()?;
                }
            }
            Ok((value, aggregates))
        }
    }

    deserializer.deserialize_map(Entries {
        keys,
        value: std::marker::PhantomData,
    })
}

/// Defines the methods that read the values that `with_exists`, `with_sum`, `with_max`,
/// `with_min`, and `with_avg` computed, for a field type whose loaded related models number
/// `$loaded`.
macro_rules! aggregate_readers {
    ($model:ty, $loaded:expr) => {
        /// Returns whether a related row exists.
        ///
        /// The method reads the value from `with_exists`, then from `with_count`, and then from
        /// the loaded models, using the first one available.
        ///
        /// # Panics
        ///
        /// Panics when the relation is neither loaded nor checked by `with_exists` or `with_count`.
        #[track_caller]
        pub fn exists(&self) -> bool {
            let loaded: fn(&Self) -> Option<usize> = $loaded;
            self.aggregates
                .exists(loaded(self), self.relation, type_name::<Self>())
        }

        /// Returns the sum of `column` over the related rows, from `with_sum`. The sum is 0 when
        /// no related row has a value.
        ///
        /// # Panics
        ///
        /// Panics when the query didn't sum the column.
        #[track_caller]
        pub fn sum<C, V: Numeric>(&self, column: Column<C, V>) -> V::Sum
        where
            $model: Model,
            C: super::QueryTable<$model>,
        {
            self.aggregates
                .read(Function::Sum, column, self.relation, type_name::<Self>())
        }

        /// Returns the largest value of `column` among the related rows, from `with_max`, or
        /// `None` when no related row has a value.
        ///
        /// # Panics
        ///
        /// Panics when the query didn't call `with_max` for the column.
        #[track_caller]
        pub fn max<C, V: Ordered>(&self, column: Column<C, V>) -> Option<V::Value>
        where
            $model: Model,
            C: super::QueryTable<$model>,
        {
            self.aggregates
                .read(Function::Max, column, self.relation, type_name::<Self>())
        }

        /// Returns the smallest value of `column` among the related rows, from `with_min`, or
        /// `None` when no related row has a value.
        ///
        /// # Panics
        ///
        /// Panics when the query didn't call `with_min` for the column.
        #[track_caller]
        pub fn min<C, V: Ordered>(&self, column: Column<C, V>) -> Option<V::Value>
        where
            $model: Model,
            C: super::QueryTable<$model>,
        {
            self.aggregates
                .read(Function::Min, column, self.relation, type_name::<Self>())
        }

        /// Returns the average of `column` over the related rows, from `with_avg`, as a float, or
        /// `None` when no related row has a value.
        ///
        /// # Panics
        ///
        /// Panics when the query didn't average the column.
        #[track_caller]
        pub fn avg<C, V: Numeric>(&self, column: Column<C, V>) -> Option<f64>
        where
            $model: Model,
            C: super::QueryTable<$model>,
        {
            self.aggregates
                .read(Function::Avg, column, self.relation, type_name::<Self>())
        }
    };
}

macro_rules! single {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        pub struct $name<T> {
            // Boxed, so a model can refer to its own type, as in a tree of categories...
            value: Option<Box<T>>,
            aggregates: Aggregates,
            relation: &'static str,
        }

        // SAFETY: a `Model` is `Send + Sync`, and so are the other fields...
        unsafe impl<T: Model> Send for $name<T> {}
        unsafe impl<T: Model> Sync for $name<T> {}
        unsafe impl<T: Model> Send for $name<Option<T>> {}
        unsafe impl<T: Model> Sync for $name<Option<T>> {}

        impl<T> $name<T> {
            #[doc(hidden)]
            #[must_use]
            pub const fn __named(relation: &'static str) -> Self {
                Self { value: None, aggregates: Aggregates::NONE, relation }
            }

            /// Returns the number of related rows that `with_count` counted, which is 0 or 1.
            ///
            /// # Panics
            ///
            /// Panics when the query didn't count the relation.
            #[track_caller]
            pub fn count(&self) -> u64 {
                self.aggregates.count(None, self.relation, type_name::<Self>())
            }

            /// Returns the loaded value, or `None` when the relation isn't loaded.
            pub fn try_loaded(&self) -> Option<&T> {
                self.value.as_deref()
            }

            /// Returns whether the relation is loaded.
            pub const fn is_loaded(&self) -> bool {
                self.value.is_some()
            }

            #[doc(hidden)]
            pub fn __serialize<S: Serializer>(
                &self,
                keys: &'static RelationKeys,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error>
            where
                T: Serialize,
            {
                serialize_entries(serializer, keys, self.value.as_deref(), &self.aggregates)
            }

            #[doc(hidden)]
            pub fn __deserialize<'de, D: Deserializer<'de>>(
                deserializer: D,
                relation: &'static str,
                keys: &'static RelationKeys,
            ) -> std::result::Result<Self, D::Error>
            where
                T: Deserialize<'de>,
            {
                let (value, aggregates) = deserialize_entries(deserializer, keys)?;
                Ok(Self { value: value.map(Box::new), aggregates, relation })
            }
        }

        impl<N: Model> $name<N> {
            aggregate_readers!(N, |field| field.value.as_ref().map(|_| 1));
        }

        impl<N: Model> $name<Option<N>> {
            aggregate_readers!(N, |field| field.value.as_deref().map(|value| usize::from(value.is_some())));
        }

        /// Reads the loaded value.
        ///
        /// # Panics
        ///
        /// Panics when the relation isn't loaded, with a message that names the `with` call that
        /// loads it.
        impl<T> Deref for $name<T> {
            type Target = T;

            #[track_caller]
            fn deref(&self) -> &T {
                match &self.value {
                    Some(value) => value,
                    None => not_loaded(self.relation, type_name::<Self>()),
                }
            }
        }

        /// Converts the loaded model into mail recipients through the model's own `Address`
        /// conversion, so callers can write `mail::to(&order.user)`.
        impl<'a, T> crate::mail::address::Recipients for &'a $name<T>
        where
            &'a T: Into<crate::mail::address::Address>,
        {
            #[track_caller]
            fn into_addresses(self) -> Vec<crate::mail::address::Address> {
                vec![(&**self).into()]
            }
        }

        /// Converts the loaded model into notifiables, so callers can write
        /// `notification::to(&invoice.user)`.
        impl<'a, T> crate::notification::Notifiables<'a, T> for &'a $name<T> {
            #[track_caller]
            fn into_notifiables(self) -> Vec<&'a T> {
                vec![&**self]
            }
        }

        /// Gives mutable access to the loaded value, such as to load its own relations.
        ///
        /// # Panics
        ///
        /// Panics when the relation isn't loaded, the same way reading the relation does.
        impl<T> DerefMut for $name<T> {
            #[track_caller]
            fn deref_mut(&mut self) -> &mut T {
                match &mut self.value {
                    Some(value) => value,
                    None => not_loaded(self.relation, type_name::<Self>()),
                }
            }
        }

        impl<T> Default for $name<T> {
            fn default() -> Self {
                Self::__named("")
            }
        }

        impl<T: Clone> Clone for $name<T> {
            fn clone(&self) -> Self {
                Self { value: self.value.clone(), aggregates: self.aggregates.clone(), relation: self.relation }
            }
        }

        impl<T: PartialEq> PartialEq for $name<T> {
            fn eq(&self, other: &Self) -> bool {
                self.value == other.value && self.aggregates == other.aggregates
            }
        }

        impl<T: fmt::Debug> fmt::Debug for $name<T> {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                match &self.value {
                    Some(value) => value.fmt(formatter),
                    None if self.aggregates.is_empty() => formatter.write_str("NotLoaded"),
                    None => self.aggregates.fmt(formatter),
                }
            }
        }

        impl<N: Model> Slot<N> for $name<N> {
            const HOLDS_ONE: bool = true;
            type Join = ();

            fn fill(&mut self, related: Vec<(N, ())>, relation: &'static str) -> Result<()> {
                let Some((model, ())) = related.into_iter().next() else {
                    return Err(crate::error::fail(format!(
                        "{relation} found no `{}`; declare the field `{}<Option<{}>>` if it can be empty",
                        N::META.name,
                        stringify!($name),
                        N::META.name,
                    )));
                };
                self.value = Some(Box::new(model));
                Ok(())
            }

            fn loaded_mut(&mut self) -> Option<Vec<&mut N>> {
                self.value.as_deref_mut().map(|model| vec![model])
            }

            fn aggregates(&self) -> &Aggregates {
                &self.aggregates
            }

            fn aggregates_mut(&mut self) -> &mut Aggregates {
                &mut self.aggregates
            }
        }

        impl<N: Model> Slot<N> for $name<Option<N>> {
            const HOLDS_ONE: bool = true;
            type Join = ();

            fn fill(&mut self, related: Vec<(N, ())>, _relation: &'static str) -> Result<()> {
                self.value = Some(Box::new(related.into_iter().next().map(|(model, ())| model)));
                Ok(())
            }

            fn loaded_mut(&mut self) -> Option<Vec<&mut N>> {
                self.value.as_deref_mut().map(|model| model.iter_mut().collect())
            }

            fn aggregates(&self) -> &Aggregates {
                &self.aggregates
            }

            fn aggregates_mut(&mut self) -> &mut Aggregates {
                &mut self.aggregates
            }
        }
    };
}

macro_rules! list {
    (@item $model:ident) => { $model };
    (@item $model:ident $join:ident) => { <$join as JoinItem<$model>>::Item };
    (@join) => { () };
    (@join $join:ident) => { $join };
    ($(#[$doc:meta])* $name:ident $(<$join:ident>)?) => {
        $(#[$doc])*
        pub struct $name<T $(, $join: JoinItem<T> = ())?> {
            models: Option<Vec<list!(@item T $($join)?)>>,
            aggregates: Aggregates,
            relation: &'static str,
        }

        // SAFETY: a `JoinItem`'s item is `Send + Sync`, and so are the other fields...
        unsafe impl<T: Model $(, $join: JoinItem<T>)?> Send for $name<T $(, $join)?> {}
        unsafe impl<T: Model $(, $join: JoinItem<T>)?> Sync for $name<T $(, $join)?> {}

        impl<T $(, $join: JoinItem<T>)?> $name<T $(, $join)?> {
            #[doc(hidden)]
            #[must_use]
            pub const fn __named(relation: &'static str) -> Self {
                Self { models: None, aggregates: Aggregates::NONE, relation }
            }

            /// Returns the loaded models, or `None` when the relation isn't loaded.
            pub fn try_loaded(&self) -> Option<&[list!(@item T $($join)?)]> {
                self.models.as_deref()
            }

            /// Returns whether the relation is loaded.
            pub const fn is_loaded(&self) -> bool {
                self.models.is_some()
            }

            /// Returns the number of related rows that `with_count` counted, or the number of
            /// loaded models when the query didn't count them.
            ///
            /// # Panics
            ///
            /// Panics when the relation is neither counted nor loaded.
            #[track_caller]
            pub fn count(&self) -> u64 {
                self.aggregates.count(self.models.as_ref().map(Vec::len), self.relation, type_name::<Self>())
            }

            aggregate_readers!(T, |field| field.models.as_ref().map(Vec::len));

            #[doc(hidden)]
            pub fn __serialize<S: Serializer>(
                &self,
                keys: &'static RelationKeys,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error>
            where
                list!(@item T $($join)?): Serialize,
            {
                serialize_entries(serializer, keys, self.models.as_deref(), &self.aggregates)
            }

            #[doc(hidden)]
            pub fn __deserialize<'de, D: Deserializer<'de>>(
                deserializer: D,
                relation: &'static str,
                keys: &'static RelationKeys,
            ) -> std::result::Result<Self, D::Error>
            where
                list!(@item T $($join)?): Deserialize<'de>,
            {
                let (models, aggregates) = deserialize_entries(deserializer, keys)?;
                Ok(Self { models, aggregates, relation })
            }
        }

        /// Reads the loaded models.
        ///
        /// # Panics
        ///
        /// Panics when the relation isn't loaded, with a message that names the `with` call that
        /// loads it.
        impl<T $(, $join: JoinItem<T>)?> Deref for $name<T $(, $join)?> {
            type Target = [list!(@item T $($join)?)];

            #[track_caller]
            fn deref(&self) -> &Self::Target {
                match &self.models {
                    Some(models) => models,
                    None => not_loaded(self.relation, type_name::<Self>()),
                }
            }
        }

        /// Gives mutable access to the loaded models, such as to count or load their own
        /// relations.
        ///
        /// # Panics
        ///
        /// Panics when the relation isn't loaded, the same way reading the relation does.
        impl<T $(, $join: JoinItem<T>)?> DerefMut for $name<T $(, $join)?> {
            #[track_caller]
            fn deref_mut(&mut self) -> &mut Self::Target {
                match &mut self.models {
                    Some(models) => models,
                    None => not_loaded(self.relation, type_name::<Self>()),
                }
            }
        }

        impl<'a, T $(, $join: JoinItem<T>)?> IntoIterator for &'a $name<T $(, $join)?> {
            type Item = &'a list!(@item T $($join)?);
            type IntoIter = std::slice::Iter<'a, list!(@item T $($join)?)>;

            #[track_caller]
            fn into_iter(self) -> Self::IntoIter {
                self.iter()
            }
        }

        /// Converts the loaded models into mail recipients through each model's own `Address`
        /// conversion, so callers can write `mail::to(&team.members)`.
        impl<'a, T $(, $join: JoinItem<T>)?> crate::mail::address::Recipients for &'a $name<T $(, $join)?>
        where
            &'a list!(@item T $($join)?): crate::mail::address::Recipients,
        {
            #[track_caller]
            fn into_addresses(self) -> Vec<crate::mail::address::Address> {
                self.iter()
                    .flat_map(crate::mail::address::Recipients::into_addresses)
                    .collect()
            }
        }

        /// Converts the loaded models into notifiables, so callers can write
        /// `notification::to(&team.members)`.
        impl<'a, T $(, $join: JoinItem<T>)?> crate::notification::Notifiables<'a, T> for &'a $name<T $(, $join)?>
        where
            &'a list!(@item T $($join)?): crate::notification::Notifiables<'a, T>,
        {
            #[track_caller]
            fn into_notifiables(self) -> Vec<&'a T> {
                self.iter()
                    .flat_map(crate::notification::Notifiables::into_notifiables)
                    .collect()
            }
        }

        impl<T $(, $join: JoinItem<T>)?> Default for $name<T $(, $join)?> {
            fn default() -> Self {
                Self::__named("")
            }
        }

        impl<T $(, $join: JoinItem<T>)?> Clone for $name<T $(, $join)?>
        where
            list!(@item T $($join)?): Clone,
        {
            fn clone(&self) -> Self {
                Self { models: self.models.clone(), aggregates: self.aggregates.clone(), relation: self.relation }
            }
        }

        impl<T $(, $join: JoinItem<T>)?> PartialEq for $name<T $(, $join)?>
        where
            list!(@item T $($join)?): PartialEq,
        {
            fn eq(&self, other: &Self) -> bool {
                self.models == other.models && self.aggregates == other.aggregates
            }
        }

        impl<T $(, $join: JoinItem<T>)?> fmt::Debug for $name<T $(, $join)?>
        where
            list!(@item T $($join)?): fmt::Debug,
        {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                match &self.models {
                    Some(models) => models.fmt(formatter),
                    None if self.aggregates.is_empty() => formatter.write_str("NotLoaded"),
                    None => self.aggregates.fmt(formatter),
                }
            }
        }

        impl<N: Model $(, $join: JoinItem<N>)?> Slot<N> for $name<N $(, $join)?> {
            type Join = list!(@join $($join)?);

            fn fill(&mut self, related: Vec<(N, Self::Join)>, _relation: &'static str) -> Result<()> {
                let items = related.into_iter().map(|(model, join)| <Self::Join as JoinItem<N>>::__item(model, join));
                self.models = Some(items.collect());
                Ok(())
            }

            fn loaded_mut(&mut self) -> Option<Vec<&mut N>> {
                let models = self.models.as_mut()?;
                Some(models.iter_mut().map(<Self::Join as JoinItem<N>>::__model_mut).collect())
            }

            fn aggregates(&self) -> &Aggregates {
                &self.aggregates
            }

            fn aggregates_mut(&mut self) -> &mut Aggregates {
                &mut self.aggregates
            }
        }
    };
}

single! {
    /// A model that this model refers to with a foreign key, such as a post's author.
    ///
    /// Declare it with `#[belongs_to]`. The field holds the related model once `with` or `load`
    /// loads it, and derefs to it. Dereferencing the field before then panics, while
    /// [`try_loaded`](Self::try_loaded) returns `None`.
    ///
    /// `BelongsTo<User>` needs a foreign key that isn't an `Option`, and loading it fails when no
    /// user has the key. For a foreign key that is an `Option`, use `BelongsTo<Option<User>>`,
    /// which derefs to `Option<User>`.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::model::{BelongsTo, model};
    ///
    /// #[model]
    /// pub struct User {
    ///     pub id: i64,
    ///     pub name: String,
    /// }
    ///
    /// #[model]
    /// pub struct Post {
    ///     pub id: i64,
    ///     pub user_id: i64,
    ///     pub editor_id: Option<i64>,
    ///     #[belongs_to]
    ///     pub user: BelongsTo<User>,
    ///     #[belongs_to]
    ///     pub editor: BelongsTo<Option<User>>,
    /// }
    ///
    /// let post = Post::query()
    ///     .with(Post::user)
    ///     .with(Post::editor)
    ///     .find_or_fail(1)
    ///     .await?;
    ///
    /// let author: &str = &post.user.name;
    /// let editor: Option<&str> = post.editor.as_ref().map(|editor| editor.name.as_str());
    /// # Ok(()) }
    /// ```
    BelongsTo
}

single! {
    /// The one model that refers to this model with a foreign key, such as a user's profile.
    ///
    /// Declare it with `#[has_one]`. The field holds the related model once `with` or `load`
    /// loads it, and derefs to it. Dereferencing the field before then panics, while
    /// [`try_loaded`](Self::try_loaded) returns `None`.
    ///
    /// `HasOne<Profile>` fails to load when the parent has no profile. `HasOne<Option<Profile>>`
    /// derefs to `Option<Profile>` instead.
    HasOne
}

single! {
    /// The one model whose `#[morph_to]` relation refers to this model, such as a post's image.
    ///
    /// Declare it with `#[morph_one]`, naming the related model's `#[morph_to]` relation, as in
    /// `#[morph_one(Image::imageable)]`. Like [`HasOne`], the field holds the related model once
    /// `with` or `load` loads it, and derefs to it. `MorphOne<Option<Image>>` derefs to
    /// `Option<Image>`.
    MorphOne
}

single! {
    /// The one model that this model reaches through an intermediate model, such as the owner of
    /// a mechanic's car.
    ///
    /// Declare it with `#[has_one_through]`, naming this model's relation to the intermediate
    /// model and the intermediate model's relation to the related model, as in
    /// `#[has_one_through(Mechanic::car, Car::owner)]`. Like [`HasOne`], the field holds the
    /// related model once `with` or `load` loads it, and derefs to it.
    /// `HasOneThrough<Option<Owner>>` derefs to `Option<Owner>`.
    ///
    /// To pick one of many rows through the intermediate model, such as the latest deployment,
    /// add an option such as `latest_of_many` to the attribute:
    ///
    /// ```no_run
    /// # use laravel::model::{HasMany, HasOne, HasOneThrough, model};
    /// # #[model] pub struct Deployment { pub id: i64, pub environment_id: i64 }
    /// #[model]
    /// pub struct Environment {
    ///     pub id: i64,
    ///     pub project_id: i64,
    ///     #[has_many]
    ///     pub deployments: HasMany<Deployment>,
    ///     #[has_one(latest_of_many)]
    ///     pub latest_deployment: HasOne<Option<Deployment>>,
    /// }
    ///
    /// #[model]
    /// pub struct Project {
    ///     pub id: i64,
    ///     #[has_one]
    ///     pub production: HasOne<Option<Environment>>,
    ///     #[has_one_through(Project::production, Environment::deployments, latest_of_many)]
    ///     pub production_deployment: HasOneThrough<Option<Deployment>>,
    /// }
    /// ```
    ///
    /// The second relation can't pick one of many rows itself, and it can't be a
    /// `#[belongs_to]`:
    ///
    /// ```compile_fail
    /// # use laravel::model::{HasMany, HasOne, HasOneThrough, model};
    /// # #[model] pub struct Deployment { pub id: i64, pub environment_id: i64 }
    /// # #[model]
    /// # pub struct Environment {
    /// #     pub id: i64,
    /// #     pub project_id: i64,
    /// #     #[has_one(latest_of_many)]
    /// #     pub latest_deployment: HasOne<Option<Deployment>>,
    /// # }
    /// #[model]
    /// pub struct Project {
    ///     pub id: i64,
    ///     #[has_one]
    ///     pub production: HasOne<Option<Environment>>,
    ///     #[has_one_through(Project::production, Environment::latest_deployment)]
    ///     pub production_deployment: HasOneThrough<Option<Deployment>>,
    /// }
    /// ```
    HasOneThrough
}

list! {
    /// The models that this model reaches through intermediate models, such as a project's
    /// deployments through its environments.
    ///
    /// Declare it with `#[has_many_through]`, naming this model's relation to the intermediate
    /// models and the intermediate model's relation to the related models, as in
    /// `#[has_many_through(Project::environments, Environment::deployments)]`. Like [`HasMany`],
    /// the field holds the related models once `with` or `load` loads them, and derefs to a slice
    /// of them.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::model::{HasMany, HasManyThrough, model};
    ///
    /// #[model]
    /// pub struct Project {
    ///     pub id: i64,
    ///     #[has_many]
    ///     pub environments: HasMany<Environment>,
    ///     #[has_many_through(Project::environments, Environment::deployments)]
    ///     pub deployments: HasManyThrough<Deployment>,
    /// }
    ///
    /// #[model]
    /// pub struct Environment {
    ///     pub id: i64,
    ///     pub project_id: i64,
    ///     #[has_many]
    ///     pub deployments: HasMany<Deployment>,
    /// }
    ///
    /// #[model]
    /// pub struct Deployment {
    ///     pub id: i64,
    ///     pub environment_id: i64,
    ///     pub commit_hash: String,
    /// }
    ///
    /// let project = Project::query().with(Project::deployments).find_or_fail(1).await?;
    ///
    /// for deployment in &project.deployments {
    ///     println!("{}", deployment.commit_hash);
    /// }
    /// # Ok(()) }
    /// ```
    ///
    /// The second relation must belong to the model that the first relation returns:
    ///
    /// ```compile_fail
    /// # use laravel::model::{HasMany, HasManyThrough, model};
    /// # #[model] pub struct Environment { pub id: i64, pub project_id: i64, #[has_many] pub deployments: HasMany<Deployment> }
    /// # #[model] pub struct Deployment { pub id: i64, pub environment_id: i64, pub server_id: i64 }
    /// # #[model] pub struct Server { pub id: i64, pub project_id: i64, #[has_many] pub deployments: HasMany<Deployment> }
    /// #[model]
    /// pub struct Project {
    ///     pub id: i64,
    ///     #[has_many]
    ///     pub environments: HasMany<Environment>,
    ///     #[has_many_through(Project::environments, Server::deployments)]
    ///     pub deployments: HasManyThrough<Deployment>,
    /// }
    /// ```
    ///
    /// The second relation also can't be a `#[belongs_to]`, because that relation owns no rows:
    ///
    /// ```compile_fail
    /// # use laravel::model::{BelongsTo, HasMany, HasManyThrough, model};
    /// # #[model] pub struct User { pub id: i64 }
    /// # #[model]
    /// # pub struct Comment {
    /// #     pub id: i64,
    /// #     pub post_id: i64,
    /// #     pub user_id: i64,
    /// #     #[belongs_to]
    /// #     pub user: BelongsTo<User>,
    /// # }
    /// #[model]
    /// pub struct Post {
    ///     pub id: i64,
    ///     #[has_many]
    ///     pub comments: HasMany<Comment>,
    ///     #[has_many_through(Post::comments, Comment::user)]
    ///     pub commenters: HasManyThrough<User>,
    /// }
    /// ```
    HasManyThrough
}

list! {
    /// The models that refer to this model with a foreign key, such as a user's posts.
    ///
    /// Declare it with `#[has_many]`. The field holds the related models once `with` or `load`
    /// loads them, and derefs to a slice of them. Dereferencing the field before then panics,
    /// while [`try_loaded`](Self::try_loaded) returns `None`. After `with_count`,
    /// [`count`](Self::count) returns their number without loading them.
    ///
    /// ```no_run
    /// # async fn example() -> laravel::Result<()> {
    /// use laravel::model::{HasMany, model};
    ///
    /// #[model]
    /// pub struct User {
    ///     pub id: i64,
    ///     #[has_many]
    ///     pub posts: HasMany<Post>,
    /// }
    ///
    /// #[model]
    /// pub struct Post {
    ///     pub id: i64,
    ///     pub user_id: i64,
    ///     pub title: String,
    /// }
    ///
    /// let user = User::query().with(User::posts).find_or_fail(1).await?;
    ///
    /// for post in &user.posts {
    ///     println!("{}", post.title);
    /// }
    ///
    /// let newest = user.posts.last();
    /// # Ok(()) }
    /// ```
    HasMany
}

list! {
    /// The models whose `#[morph_to]` relation refers to this model, such as a post's comments.
    ///
    /// Declare it with `#[morph_many]`, naming the related model's `#[morph_to]` relation, as in
    /// `#[morph_many(Comment::commentable)]`. Like [`HasMany`], the field holds the related models
    /// once `with` or `load` loads them, and derefs to a slice of them.
    ///
    /// The `#[morph_to]` relation's `#[morph]` enum must list this model:
    ///
    /// ```compile_fail
    /// # use laravel::model::{MorphMany, MorphTo, MorphType, model, morph};
    /// # #[model] pub struct Post { pub id: i64 }
    /// #[morph]
    /// pub enum Commentable {
    ///     Post(Post),
    /// }
    ///
    /// #[model]
    /// pub struct Comment {
    ///     pub id: i64,
    ///     pub commentable_type: MorphType<Commentable>,
    ///     pub commentable_id: i64,
    ///     #[morph_to]
    ///     pub commentable: MorphTo<Commentable>,
    /// }
    ///
    /// #[model]
    /// pub struct Video {
    ///     pub id: i64,
    ///     #[morph_many(Comment::commentable)]
    ///     pub comments: MorphMany<Comment>,
    /// }
    /// ```
    MorphMany
}

list! {
    /// The models that this model is linked to through a join table, such as a post's tags.
    ///
    /// Declare it with `#[belongs_to_many]`. The field holds the related models once `with` or
    /// `load` loads them, and derefs to a slice of them. Dereferencing the field before then
    /// panics, while [`try_loaded`](Self::try_loaded) returns `None`. After `with_count`,
    /// [`count`](Self::count) returns their number without loading them.
    ///
    /// The optional second type parameter is a [`JoinRow`](super::JoinRow), which names the join
    /// table's columns to read with each related model. `BelongsToMany<Role, Membership>` derefs
    /// to a slice of [`Joined<Role, Membership>`](super::Joined). Each item derefs to a role and
    /// holds its row in `join`. Without a join row, `BelongsToMany<Tag>` derefs to a slice of tags.
    ///
    /// A create that writes related models through a relation with a join row, such as
    /// `create!(User { roles: [..] })`, leaves the field unloaded, because the join rows hold
    /// values that the create didn't read. Load the relation to read those values.
    BelongsToMany<J>
}

list! {
    /// The models that this model is linked to through a join table whose rows hold this model's
    /// morph name, such as a post's tags in a `taggables` table that links tags to both posts and
    /// videos.
    ///
    /// Declare it with `#[morph_to_many]`, naming the join row's [`MorphKey`](super::MorphKey)
    /// field, as in `#[morph_to_many(Tagging::taggable)]`. Like [`BelongsToMany`], the field holds
    /// the related models once `with` or `load` loads them. `MorphToMany<Tag, Tagging>` holds each
    /// tag with its join row.
    ///
    /// The `MorphKey` field's `#[morph]` enum must list this model:
    ///
    /// ```compile_fail
    /// # use laravel::model::{MorphKey, MorphToMany, join_row, model, morph};
    /// # #[model] pub struct Post { pub id: i64 }
    /// # #[model] pub struct Tag { pub id: i64 }
    /// #[morph]
    /// pub enum Taggable {
    ///     Post(Post),
    /// }
    ///
    /// #[join_row(table = "taggables")]
    /// pub struct Tagging {
    ///     pub taggable: MorphKey<Taggable>,
    /// }
    ///
    /// #[model]
    /// pub struct Video {
    ///     pub id: i64,
    ///     #[morph_to_many(Tagging::taggable)]
    ///     pub tags: MorphToMany<Tag>,
    /// }
    /// ```
    MorphToMany<J>
}

list! {
    /// The models of one type that are linked to this model through a join table whose rows hold
    /// their morph name, such as a tag's posts.
    ///
    /// Declare it with `#[morphed_by_many]`, naming the join row's [`MorphKey`](super::MorphKey)
    /// field, as in `#[morphed_by_many(Tagging::taggable)]`. Declare one field for each type, such
    /// as `posts` and `videos`. Like [`BelongsToMany`], the field holds the related models once
    /// `with` or `load` loads them.
    MorphedByMany<J>
}
