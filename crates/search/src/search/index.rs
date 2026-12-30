//! What a searchable model declares: its index and the role of each marked field.

use serde_json::{Map, Number, Value as Json};

use super::Searchable;
use super::config::Search as Settings;
use crate::Result;
use crate::db::Value;
use crate::model::Model;

/// A searchable model's index: its name, its key, and its marked fields, which every engine reads
/// to build its settings.
#[derive(Debug, Clone)]
pub struct Index {
    /// The index's name, with the configured prefix, such as `posts`.
    pub name: String,
    /// The model's struct name, such as `Post`, for messages.
    pub model: &'static str,
    /// The model's key column, which every document holds.
    pub key: &'static str,
    /// The type of the model's key.
    pub key_kind: Kind,
    /// The model's fields marked `#[search(..)]`, in field order.
    pub fields: &'static [Field],
    /// The dimensions of `#[model(searchable(embedding(dimensions = N)))]`, for a model whose
    /// rows the application embeds. Each document then holds the row's embedding under
    /// [`EMBEDDING_COLUMN`], when the row's text isn't blank.
    pub dimensions: Option<u32>,
}

/// The column of an embedding model's table, and the field of its documents, that holds each row's
/// embedding.
pub const EMBEDDING_COLUMN: &str = "embedding";

impl Index {
    /// The index of `M`, named with the current application's prefix.
    #[must_use]
    pub fn of<M: Searchable>() -> Self {
        Self {
            name: format!("{}{}", Settings::current().prefix, M::__INDEX),
            model: M::META.name,
            key: M::META.key.name(),
            key_kind: M::__KEY,
            fields: M::__FIELDS,
            dimensions: M::__DIMENSIONS,
        }
    }

    /// The marked field named `name`.
    #[must_use]
    pub fn field(&self, name: &str) -> Option<&Field> {
        self.fields.iter().find(|field| field.name == name)
    }

    /// Whether the field named `name` may hold no value, as an `Option` does. The key always has
    /// one.
    #[must_use]
    pub fn optional(&self, name: &str) -> bool {
        self.field(name).is_some_and(|field| field.optional)
    }
}

/// A field marked `#[search(..)]`, with the roles its marks give it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Field {
    /// The column's name.
    pub name: &'static str,
    /// The type of the field's values, from the field's Rust type.
    pub kind: Kind,
    /// Whether the field's type is an `Option`.
    pub optional: bool,
    /// How a search matches the field as text, or `None` when it doesn't.
    pub text: Option<Text>,
    /// How much a match in this field counts against matches in other text fields. The default is 1.
    pub weight: u32,
    /// Whether a search may filter on the field.
    pub filter: bool,
    /// Whether a search may order by the field.
    pub sort: bool,
}

/// How a search matches a text field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Text {
    /// `#[search]`: the field contains the terms.
    Contains,
    /// `#[search(prefix)]`: the field starts with the terms.
    Prefix,
    /// `#[search(full_text)]`: the field has the terms' words, through a full-text index.
    FullText,
}

/// The type of a field's values in the index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A `String`.
    Text,
    /// A signed or unsigned integer.
    Integer,
    /// An `f32`, `f64`, or `Decimal`, stored as a JSON number.
    Float,
    /// A `bool`.
    Bool,
    /// A `Timestamp`, stored as Unix seconds.
    Timestamp,
    /// A `Date`, stored as the Unix seconds of its midnight in UTC.
    Date,
    /// A `Uuid` or `Ulid`, stored as text.
    Id,
}

/// A document's field values by name, which the macros build.
#[doc(hidden)]
pub type __Values = Map<String, Json>;

/// What `#[model(searchable)]` declares about a model.
#[doc(hidden)]
pub trait __Declared {
    const __INDEX: &'static str;
    const __KEY: Kind;
    /// The key's column name.
    const __KEY_NAME: &'static str;
    const __FIELDS: &'static [Field];
    /// The name of the document struct that builds the model's documents, from whose `From` any
    /// column may feed them.
    const __DOCUMENT: Option<&'static str>;
    /// The dimensions of the rows' embeddings, for a model the application embeds.
    const __DIMENSIONS: Option<u32>;

    /// The values of the marked fields, by column name.
    fn __fields(&self) -> Map<String, Json>;
}

/// What `#[derive(search::Document)]` declares about a document struct.
#[doc(hidden)]
pub trait __Document {
    const __FIELDS: &'static [Field];

    /// The values of the marked fields, by field name.
    fn __fields(&self) -> Map<String, Json>;
}

/// A type that a `#[search(..)]` field may have.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`#[search]` can't index a field of type `{Self}`",
    label = "a field marked `#[search(..)]`",
    note = "a searchable field is a `String`, an integer, a float, a `Decimal`, a `bool`, a `Timestamp`, a `Date`, a `Uuid`, a `Ulid`, or an `Option` of one; remove the mark from other fields"
)]
pub trait __FieldType {
    const KIND: Kind;
    const OPTIONAL: bool = false;

    /// The value as the index stores it.
    fn __json(&self) -> Json;
}

macro_rules! kinds {
    ($($kind:ident: $($ty:ty),* => $json:expr;)*) => { $($(
        impl __FieldType for $ty {
            const KIND: Kind = Kind::$kind;

            fn __json(&self) -> Json {
                let json: fn(&$ty) -> Json = $json;
                json(self)
            }
        }
    )*)* };
}

kinds! {
    Text: String => |text| Json::String(text.clone());
    Integer: i8, i16, i32, i64, u8, u16, u32, u64 => |number| Json::Number((*number).into());
    Float: f32 => |number| float_json(f64::from(*number));
    Float: f64 => |number| float_json(*number);
    Float: crate::numeric::Decimal => |number| number.to_f64().map_or(Json::Null, float_json);
    Bool: bool => |value| Json::Bool(*value);
    Timestamp: jiff::Timestamp => |time| json(&Value::Timestamp(Some(*time)));
    Date: jiff::civil::Date => |date| json(&Value::Date(Some(*date)));
    Id: uuid::Uuid => |id| Json::String(id.to_string());
    Id: laravel_core::str::Ulid => |id| Json::String(id.to_string());
}

fn float_json(value: f64) -> Json {
    Number::from_f64(value).map_or(Json::Null, Json::Number)
}

impl<T: __FieldType> __FieldType for Option<T> {
    const KIND: Kind = T::KIND;
    const OPTIONAL: bool = true;

    fn __json(&self) -> Json {
        self.as_ref().map_or(Json::Null, T::__json)
    }
}

/// An embedding as an array of JSON numbers.
pub(crate) fn vector_json(vector: &[f32]) -> Json {
    Json::Array(vector.iter().map(|number| float_json(f64::from(*number))).collect())
}

/// A type that `#[search]`, `#[search(prefix)]`, and `#[search(full_text)]` match as text.
#[doc(hidden)]
#[diagnostic::on_unimplemented(
    message = "`#[search]` matches text, and `{Self}` isn't text",
    label = "a field marked to match as text",
    note = "match a `String` field as text, or mark a field of another type `#[search(filterable)]` or `#[search(sortable)]`"
)]
pub trait __SearchText {}

impl __SearchText for String {}

impl<T: __SearchText> __SearchText for Option<T> {}

/// Fails to compile unless `T` is text, for a field that a search matches as text.
#[doc(hidden)]
pub const fn __text<T: __SearchText>() {}

/// The compile-time checks of a search document's text fields against the model `M` it documents,
/// which `#[derive(search::Document)]` writes at each field and `#[model(searchable(document = ..))]`
/// evaluates: a text field isn't the model's key, and holds text.
#[doc(hidden)]
pub trait __Checked<M: __Declared> {
    const __CHECKED: ();
}

/// Whether `name` is the key's column name of `M`.
#[doc(hidden)]
#[must_use]
pub const fn __is_key<M: __Declared>(name: &str) -> bool {
    same(M::__KEY_NAME.as_bytes(), name.as_bytes())
}

/// Whether a search matches `T` as text.
#[doc(hidden)]
#[must_use]
pub const fn __is_text<T: __FieldType>() -> bool {
    matches!(T::KIND, Kind::Text)
}

const fn same(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut position = 0;
    while position < left.len() {
        if left[position] != right[position] {
            return false;
        }
        position += 1;
    }

    true
}

/// A model's row as an index stores it: the key, and each marked field's value by its column
/// name. Times are Unix seconds, and UUIDs and ULIDs are text.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct Document {
    /// The model's key, such as `5` or a UUID's text.
    pub key: Json,
    /// The marked fields' values, by column name. It holds the key's column too when the key is
    /// marked.
    pub fields: Map<String, Json>,
}

impl Document {
    pub(crate) fn of<M: Searchable>(model: &M) -> Result<Self> {
        Ok(Self {
            key: key_json::<M>(M::META.key.get(model))?,
            fields: model.__fields(),
        })
    }

    /// The values of `fields` that hold text, joined with blank lines, skipping blank ones.
    pub(crate) fn text<'a>(&self, fields: impl IntoIterator<Item = &'a Field>) -> String {
        fields
            .into_iter()
            .filter_map(|field| match self.fields.get(field.name) {
                Some(Json::String(text)) if !text.trim().is_empty() => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }
}

pub(crate) fn key_json<M: Model>(key: &M::Key) -> Result<Json> {
    Ok(serde_json::to_value(key)?)
}

/// A database value of a marked field as an index stores it. Times are Unix seconds, and IDs are
/// text.
pub(crate) fn json(value: &Value<'_>) -> Json {
    fn number<T: Into<Number>>(value: Option<T>) -> Json {
        value.map_or(Json::Null, |value| Json::Number(value.into()))
    }
    fn text(value: Option<impl ToString>) -> Json {
        value.map_or(Json::Null, |value| Json::String(value.to_string()))
    }

    match value {
        Value::Boolean(value) => value.map_or(Json::Null, Json::Bool),
        Value::SmallInteger(value) => number(*value),
        Value::Integer(value) => number(*value),
        Value::BigInteger(value) => number(*value),
        Value::UnsignedInteger(value) => number(*value),
        Value::Real(value) => value.map_or(Json::Null, |value| float_json(f64::from(value))),
        Value::Double(value) => value.map_or(Json::Null, float_json),
        Value::Decimal(value) => value
            .as_deref()
            .and_then(crate::numeric::Decimal::to_f64)
            .map_or(Json::Null, float_json),
        Value::Text(value) => text(value.as_deref()),
        Value::Timestamp(value) => number(value.map(|time| time.as_second())),
        Value::Date(value) => number(value.and_then(|date| {
            date.to_zoned_datetime(jiff::tz::TimeZone::UTC)
                .ok()
                .map(|midnight| midnight.timestamp().as_second())
        })),
        Value::Uuid(value) => text(*value),
        Value::Ulid(value) => text(*value),
        // `__FieldType` admits only the types above...
        _ => Json::Null,
    }
}
