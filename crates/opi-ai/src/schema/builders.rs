//! Constructors for plain JSON Schema objects. Options are the JSON keywords
//! or annotations supported by each constructor, such as `minLength` for
//! strings and `default` for annotations.

use std::collections::HashSet;

use serde_json::{Map, Value, json};

use super::{SchemaError, js::js_keys};

fn with_keywords(mut schema: Value, options: Map<String, Value>) -> Value {
    schema
        .as_object_mut()
        .expect("builder JSON object")
        .extend(options);
    schema
}

/// A string with optional length bounds, pattern or format.
pub fn str(options: Map<String, Value>) -> Value {
    with_keywords(json!({"type": "string"}), options)
}

/// A number with optional numeric bounds.
pub fn num(options: Map<String, Value>) -> Value {
    with_keywords(json!({"type": "number"}), options)
}

/// An integer with optional numeric bounds.
pub fn int(options: Map<String, Value>) -> Value {
    with_keywords(json!({"type": "integer"}), options)
}

/// A boolean.
pub fn bool(options: Map<String, Value>) -> Value {
    with_keywords(json!({"type": "boolean"}), options)
}

/// The value `null`.
pub fn nul(options: Map<String, Value>) -> Value {
    with_keywords(json!({"type": "null"}), options)
}

/// Any JSON value.
pub fn unknown(options: Map<String, Value>) -> Value {
    Value::Object(options)
}

/// Exactly the given value.
pub fn lit(value: Value, options: Map<String, Value>) -> Value {
    with_keywords(json!({"const": value}), options)
}

/// Any of the given literal values.
pub fn one_of(values: Vec<Value>, options: Map<String, Value>) -> Value {
    with_keywords(json!({"enum": values}), options)
}

/// A value accepted by any given schema.
pub fn union(schemas: Vec<Value>, options: Map<String, Value>) -> Value {
    with_keywords(json!({"anyOf": schemas}), options)
}

/// A value accepted by `schema`, or `null`.
pub fn nullable(schema: Value, options: Map<String, Value>) -> Value {
    union(vec![schema, nul(Map::new())], options)
}

/// An array with elements validated by `items`.
pub fn arr(items: Value, options: Map<String, Value>) -> Value {
    with_keywords(json!({"type": "array", "items": items}), options)
}

/// An array whose elements match the schemas at the corresponding positions.
pub fn tuple(items: Vec<Value>, options: Map<String, Value>) -> Value {
    let length = items.len();
    with_keywords(
        json!({"type": "array", "prefixItems": items, "items": false, "minItems": length}),
        options,
    )
}

/// An object whose values all match the given schema.
pub fn map(value: Value, options: Map<String, Value>) -> Value {
    with_keywords(
        json!({"type": "object", "additionalProperties": value}),
        options,
    )
}

/// A named object property, required unless marked optional.
pub enum Property {
    Required(Value),
    Optional(Value),
}

impl From<Value> for Property {
    fn from(schema: Value) -> Self {
        Self::Required(schema)
    }
}

/// Mark an object property as optional. Its schema still applies when present.
pub fn opt(schema: Value) -> Property {
    Property::Optional(schema)
}

/// An object with the given properties. Set the `open` option to allow extra properties.
pub fn obj<K: Into<String>>(
    properties: impl IntoIterator<Item = (K, Property)>,
    mut options: Map<String, Value>,
) -> Value {
    let open = options.shift_remove("open") == Some(Value::Bool(true));
    let mut fields = Map::new();
    let mut optional = HashSet::new();
    for (name, field) in properties {
        let name = name.into();
        let schema = match field {
            Property::Required(schema) => {
                optional.remove(&name);
                schema
            }
            Property::Optional(schema) => {
                optional.insert(name.clone());
                schema
            }
        };
        fields.insert(name, schema);
    }
    let required: Vec<_> = js_keys(&fields)
        .into_iter()
        .filter(|&name| !optional.contains(name))
        .map(str::to_owned)
        .collect();
    let mut schema = json!({"type": "object", "properties": fields});
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    if !open {
        schema["additionalProperties"] = Value::Bool(false);
    }
    with_keywords(schema, options)
}

/// A recursive object schema. The closure receives a reference to the
/// resource named by `id` and must return a schema object.
pub fn recursive(
    id: impl Into<String>,
    build: impl FnOnce(Value) -> Value,
) -> Result<Value, SchemaError> {
    let id = id.into();
    let mut schema = build(json!({"$ref": id}));
    let object = schema
        .as_object_mut()
        .ok_or_else(|| SchemaError::InvalidSchema {
            path: String::new(),
        })?;
    object.insert("$id".to_owned(), Value::String(id));
    Ok(schema)
}
