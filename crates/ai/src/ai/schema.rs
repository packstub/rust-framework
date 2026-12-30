//! JSON Schema generation and validation for structured outputs and tool parameters.

use std::collections::{BTreeMap, HashMap};

use serde::Serialize;
use serde_json::{Map, Value, json};

/// A Rust type whose shape can be described as a JSON Schema for structured outputs and tools.
///
/// Derive it with `#[derive(laravel::ai::Schema)]`. Doc comments become `description` keywords,
/// `Option<T>` fields are optional, and `#[validate(..)]` rules emit schema keywords and are
/// checked after deserialization.
pub trait Schema {
    /// The JSON Schema describing this type.
    fn schema() -> Value;

    /// Validate a deserialized value against any `#[validate(..)]` constraints on this type.
    ///
    /// # Errors
    ///
    /// Returns a list of human-readable validation errors when one or more constraints fail.
    fn validate(&self) -> Result<(), Vec<String>> {
        Ok(())
    }
}

impl Schema for String {
    fn schema() -> Value {
        json!({ "type": "string" })
    }
}

impl Schema for &str {
    fn schema() -> Value {
        json!({ "type": "string" })
    }
}

impl Schema for bool {
    fn schema() -> Value {
        json!({ "type": "boolean" })
    }
}

macro_rules! impl_int_schema {
    ($($ty:ty),* $(,)?) => {
        $(
            impl Schema for $ty {
                fn schema() -> Value {
                    json!({ "type": "integer" })
                }
            }
        )*
    };
}

impl_int_schema!(i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize);

impl Schema for f32 {
    fn schema() -> Value {
        json!({ "type": "number" })
    }
}

impl Schema for f64 {
    fn schema() -> Value {
        json!({ "type": "number" })
    }
}

impl Schema for Value {
    fn schema() -> Value {
        json!({})
    }
}

impl<T: Schema> Schema for Option<T> {
    fn schema() -> Value {
        T::schema()
    }

    fn validate(&self) -> Result<(), Vec<String>> {
        match self {
            Some(inner) => inner.validate(),
            None => Ok(()),
        }
    }
}

impl<T: Schema> Schema for Vec<T> {
    fn schema() -> Value {
        json!({
            "type": "array",
            "items": T::schema(),
        })
    }

    fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        for (index, item) in self.iter().enumerate() {
            if let Err(item_errors) = item.validate() {
                for message in item_errors {
                    errors.push(format!("[{index}].{message}"));
                }
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}

impl<T: Schema> Schema for Box<T> {
    fn schema() -> Value {
        T::schema()
    }

    fn validate(&self) -> Result<(), Vec<String>> {
        (**self).validate()
    }
}

impl<T: Schema, S> Schema for HashMap<String, T, S> {
    fn schema() -> Value {
        json!({
            "type": "object",
            "additionalProperties": T::schema(),
        })
    }

    fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        for (key, value) in self {
            if let Err(item_errors) = value.validate() {
                for message in item_errors {
                    errors.push(format!("{key}.{message}"));
                }
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}

impl<T: Schema> Schema for BTreeMap<String, T> {
    fn schema() -> Value {
        json!({
            "type": "object",
            "additionalProperties": T::schema(),
        })
    }

    fn validate(&self) -> Result<(), Vec<String>> {
        let mut errors = Vec::new();
        for (key, value) in self {
            if let Err(item_errors) = value.validate() {
                for message in item_errors {
                    errors.push(format!("{key}.{message}"));
                }
            }
        }
        if errors.is_empty() { Ok(()) } else { Err(errors) }
    }
}

#[doc(hidden)]
pub fn __from_value<T: Schema + serde::de::DeserializeOwned>(value: &Value) -> serde_json::Result<T> {
    T::deserialize(value).or_else(|error| with_defaults(value.clone(), error))
}

// Strict schemas use null for omitted fields, but Serde applies defaults only to missing keys...
pub(crate) fn with_defaults<T: Schema + serde::de::DeserializeOwned>(
    mut value: Value,
    error: serde_json::Error,
) -> serde_json::Result<T> {
    if omit_optional_nulls(&mut value, &T::schema()) {
        serde_json::from_value(value)
    } else {
        Err(error)
    }
}

fn omit_optional_nulls(value: &mut Value, schema: &Value) -> bool {
    let mut changed = false;
    if let Some(variants) = schema["anyOf"].as_array() {
        for variant in variants {
            changed |= omit_optional_nulls(value, variant);
        }
    }

    match value {
        Value::Object(fields) => {
            let required = schema["required"].as_array();
            fields.retain(|key, field| {
                if let Some(property) = schema["properties"].get(key) {
                    if field.is_null() && !required.is_some_and(|keys| keys.iter().any(|name| name == key)) {
                        changed = true;
                        return false;
                    }
                    changed |= omit_optional_nulls(field, property);
                } else if schema["additionalProperties"].is_object() {
                    changed |= omit_optional_nulls(field, &schema["additionalProperties"]);
                }
                true
            });
        }
        Value::Array(items) if schema["items"].is_object() => {
            for item in items {
                changed |= omit_optional_nulls(item, &schema["items"]);
            }
        }
        _ => {}
    }

    changed
}

/// Validate `#[validate(..)]` constraints emitted by `#[derive(Schema)]` and `#[tool]`.
#[doc(hidden)]
#[expect(
    clippy::too_many_arguments,
    reason = "internal macro entry point for schema validation rules"
)]
pub fn __validate_constraints<T: Serialize>(
    value: &T,
    field: &str,
    min_value: Option<f64>,
    max_value: Option<f64>,
    min_length: Option<usize>,
    max_length: Option<usize>,
    min_items: Option<usize>,
    max_items: Option<usize>,
    pattern: Option<&str>,
    errors: &mut Vec<String>,
) {
    let Ok(json) = serde_json::to_value(value) else {
        return;
    };

    if let Some(number) = json.as_f64() {
        if let Some(min) = min_value
            && number < min
        {
            errors.push(format!("{field} must be at least {min}"));
        }
        if let Some(max) = max_value
            && number > max
        {
            errors.push(format!("{field} must be at most {max}"));
        }
    }

    if let Some(text) = json.as_str() {
        let len = text.chars().count();
        if let Some(min) = min_length
            && len < min
        {
            errors.push(format!("{field} must be at least {min} characters"));
        }
        if let Some(max) = max_length
            && len > max
        {
            errors.push(format!("{field} must be at most {max} characters"));
        }
        if let Some(pat) = pattern
            && let Ok(regex) = regex::Regex::new(pat)
            && !regex.is_match(text)
        {
            errors.push(format!("{field} doesn't match pattern `{pat}`"));
        }
    }

    if let Some(items) = json.as_array() {
        if let Some(min) = min_items
            && items.len() < min
        {
            errors.push(format!("{field} must have at least {min} items"));
        }
        if let Some(max) = max_items
            && items.len() > max
        {
            errors.push(format!("{field} must have at most {max} items"));
        }
    }
}

/// Generate a synthetic JSON value matching `schema`, used by `ai::fake()` when a structured agent
/// has no explicit reply configured.
pub(crate) fn example_from_schema(schema: &Value) -> Value {
    if let Some(constant) = schema.get("const") {
        return constant.clone();
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array)
        && let Some(first) = values.first()
    {
        return first.clone();
    }
    if let Some(branches) = schema.get("anyOf").and_then(Value::as_array)
        && let Some(first) = branches.first()
    {
        return example_from_schema(first);
    }

    match schema.get("type").and_then(Value::as_str) {
        Some("string") => {
            let min_len = schema
                .get("minLength")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .try_into()
                .unwrap_or(0);
            let mut text = "example".to_owned();
            while text.len() < min_len {
                text.push('a');
            }
            if let Some(max_len) = schema.get("maxLength").and_then(Value::as_u64) {
                let max_len: usize = max_len.try_into().unwrap_or(text.len());
                text.truncate(max_len);
            }
            Value::String(text)
        }
        Some("boolean") => Value::Bool(false),
        Some("integer") => {
            let min = schema.get("minimum").and_then(Value::as_f64).unwrap_or(0.0);
            let val = if min > 0.0 { min.ceil() as i64 } else { 0 };
            json!(val)
        }
        Some("number") => {
            let min = schema.get("minimum").and_then(Value::as_f64).unwrap_or(0.0);
            json!(if min > 0.0 { min } else { 0.0 })
        }
        Some("array") => {
            let min_items: usize = schema
                .get("minItems")
                .and_then(Value::as_u64)
                .unwrap_or(0)
                .try_into()
                .unwrap_or(0);
            let item_schema = schema.get("items").unwrap_or(&Value::Null);
            let items: Vec<Value> = (0..min_items).map(|_| example_from_schema(item_schema)).collect();
            Value::Array(items)
        }
        Some("object") => {
            let mut map = Map::new();
            let required: Vec<&str> = schema
                .get("required")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            if let Some(props) = schema.get("properties").and_then(Value::as_object) {
                for (key, prop_schema) in props {
                    if required.contains(&key.as_str()) {
                        map.insert(key.clone(), example_from_schema(prop_schema));
                    }
                }
            }
            Value::Object(map)
        }
        _ => Value::Null,
    }
}
