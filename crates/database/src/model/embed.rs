//! Model fields that span several columns.
//!
//! A [`#[derive(db::Embed)]`](macro@crate::db::Embed) struct groups related columns into one
//! field, such as a `Money` value stored in `total_amount` and `total_currency`.

use super::lifecycle::Draft;
use super::{Column, Field};
use crate::Result;
use crate::db::{IntoExpr, Row, Value};

/// A struct whose fields are columns of a model's table.
///
/// A model field marked `#[embed]` holds the struct. Derive the trait with
/// [`#[derive(db::Embed)]`](macro@crate::db::Embed).
pub trait Embed: Clone + Send + Sync + Sized + 'static {
    /// The typed columns of a model field that holds the struct, such as `Order::total`.
    ///
    /// The value has a [`Column`] for each of the struct's fields, such as `Order::total.amount`.
    type Of<M: 'static>: ColumnsOf<M, Value = Self>;

    /// The struct's field names. Each column's name ends with one of them.
    #[doc(hidden)]
    const __NAMES: &'static [&'static str];

    /// Reads the struct from a row whose columns have the given `names`, in field order.
    #[doc(hidden)]
    fn __decode(row: &Row, names: &'static [&'static str]) -> Result<Self>;
}

/// The columns that one setter of a create or an update writes.
///
/// The columns are either a single [`Column`] or the typed columns of an [`Embed`] struct, which
/// write one column per field.
#[doc(hidden)]
pub trait ColumnsOf<M>: Copy + Send + Sync + 'static {
    /// The value the setter takes.
    type Value: Clone + Send + Sync + 'static;

    /// The name of the first column. A later value for the same name replaces an earlier one.
    fn __name(&self) -> &'static str;

    /// Appends the name of each column to `names`.
    fn __names(&self, names: &mut Vec<&'static str>);

    /// Inserts `value` into the columns of `draft`.
    fn __put(&self, value: Self::Value, draft: &mut Draft<M>);

    /// Sets the model's fields to `value`.
    fn __apply(&self, value: Self::Value, model: &mut M);
}

impl<M: 'static, T: IntoExpr + Clone + Send + Sync + 'static> ColumnsOf<M> for Column<M, T> {
    type Value = T;

    fn __name(&self) -> &'static str {
        self.name()
    }

    fn __names(&self, names: &mut Vec<&'static str>) {
        names.push(self.name());
    }

    fn __put(&self, value: T, draft: &mut Draft<M>) {
        draft.set(*self, value);
    }

    fn __apply(&self, value: T, model: &mut M) {
        *self.__get_mut(model) = value;
    }
}

/// Reads the field of a model `M` that holds an [`Embed`] struct.
///
/// `#[model]` implements this trait for [`__Embedded`] with the field's position.
#[doc(hidden)]
pub trait __Embed<M>: 'static {
    type Value;

    fn get(model: &M) -> &Self::Value;

    fn get_mut(model: &mut M) -> &mut Self::Value;
}

/// The field at position `FIELD` of a model, which holds an [`Embed`] struct.
#[doc(hidden)]
#[derive(Debug)]
pub struct __Embedded<const FIELD: usize>;

/// Joins the model's own columns and the columns of its [`Embed`] fields into one list of `N`
/// columns for the model's `META`.
#[doc(hidden)]
#[must_use]
pub const fn __concat_fields<M, const N: usize>(parts: &[&[Field<M>]]) -> [Field<M>; N] {
    let mut fields = [const { Field::<M>::PLACEHOLDER }; N];
    let mut at = 0;
    let mut part = 0;
    while part < parts.len() {
        let mut index = 0;
        while index < parts[part].len() {
            let field = &parts[part][index];
            fields[at] = Field {
                name: field.name,
                field: field.field,
                value: field.value,
                required: field.required,
                relations: field.relations,
            };
            at += 1;
            index += 1;
        }
        part += 1;
    }
    assert!(at == N, "a model's columns are counted before they're listed");

    fields
}

impl<M> Field<M> {
    const PLACEHOLDER: Self = Self {
        name: "",
        field: "",
        value: no_value::<M>,
        required: false,
        relations: &[],
    };
}

fn no_value<M>(_model: &M) -> Value<'_> {
    Value::Boolean(None)
}

/// Returns the total length of the column names made by joining `prefix` to each of `names`, for
/// [`__column_names!`].
#[doc(hidden)]
#[must_use]
pub const fn __prefixed_len(prefix: &str, names: &[&str]) -> usize {
    let mut length = 0;
    let mut index = 0;
    while index < names.len() {
        length += prefix.len() + names[index].len();
        index += 1;
    }

    length
}

/// Returns the bytes of each column name made by joining `prefix` to one of `names`, one name
/// after another.
#[doc(hidden)]
#[must_use]
pub const fn __prefixed_bytes<const LENGTH: usize>(prefix: &str, names: &[&str]) -> [u8; LENGTH] {
    let mut bytes = [0; LENGTH];
    let mut at = 0;
    let mut index = 0;
    while index < names.len() {
        at = copy(&mut bytes, at, prefix.as_bytes());
        at = copy(&mut bytes, at, names[index].as_bytes());
        index += 1;
    }

    bytes
}

const fn copy<const LENGTH: usize>(bytes: &mut [u8; LENGTH], mut at: usize, from: &[u8]) -> usize {
    let mut index = 0;
    while index < from.len() {
        bytes[at] = from[index];
        at += 1;
        index += 1;
    }

    at
}

/// Returns the `N` column names that [`__prefixed_bytes`] wrote into `bytes`.
#[doc(hidden)]
#[must_use]
pub const fn __prefixed_names<const N: usize>(bytes: &'static [u8], prefix: &str, names: &[&str]) -> [&'static str; N] {
    let mut prefixed = [""; N];
    let mut rest = bytes;
    let mut index = 0;
    while index < N {
        let (name, after) = rest.split_at(prefix.len() + names[index].len());
        prefixed[index] = match core::str::from_utf8(name) {
            Ok(name) => name,
            Err(_) => panic!("a column name joins two names"),
        };
        rest = after;
        index += 1;
    }

    prefixed
}

/// Expands to the column names of an [`Embed`] struct's fields, each joined to `prefix`, as a
/// `&'static [&'static str]`, such as `["total_amount", "total_currency"]`.
#[doc(hidden)]
#[macro_export]
macro_rules! __column_names {
    ($prefix:literal, $columns:ty) => {{
        const NAMES: &[&str] = <$columns as $crate::model::Embed>::__NAMES;
        const LENGTH: usize = $crate::model::__prefixed_len($prefix, NAMES);
        const BYTES: [u8; LENGTH] = $crate::model::__prefixed_bytes::<LENGTH>($prefix, NAMES);
        const STORED: &[u8] = &BYTES;
        const PREFIXED: [&str; NAMES.len()] =
            $crate::model::__prefixed_names::<{ NAMES.len() }>(STORED, $prefix, NAMES);
        &PREFIXED
    }};
}
