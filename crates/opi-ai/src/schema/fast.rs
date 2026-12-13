//! Compiled validator for a conservative subset of closed tool schemas.

use serde_json::{Map, Number, Value};
use std::collections::HashMap;

use super::{Draft, js};

#[derive(Debug, Clone)]
pub(crate) struct FastSchema {
    root: FastNode,
}

#[derive(Debug, Clone)]
enum FastNode {
    Object {
        required: Vec<String>,
        properties: HashMap<String, FastNode>,
    },
    Array {
        items: Box<FastNode>,
    },
    String {
        min: Option<usize>,
        max: Option<usize>,
    },
    Number {
        integer: bool,
        minimum: Option<Number>,
        maximum: Option<Number>,
    },
    Boolean,
    Null,
}

impl FastSchema {
    pub(crate) fn check(&self, value: &Value) -> bool {
        self.root.check(value)
    }

    pub(crate) fn coerce(&self, value: &Value) -> Option<Value> {
        self.root.coerce(value)
    }
}

impl FastNode {
    fn coerce(&self, value: &Value) -> Option<Value> {
        match self {
            Self::Object {
                required,
                properties,
            } => {
                let object = value.as_object()?;
                if required.iter().any(|key| !object.contains_key(key)) {
                    return None;
                }
                let mut output = Map::with_capacity(object.len());
                for (key, item) in object {
                    output.insert(key.clone(), properties.get(key)?.coerce(item)?);
                }
                Some(Value::Object(output))
            }
            Self::Array { items } => Some(Value::Array(
                value
                    .as_array()?
                    .iter()
                    .map(|item| items.coerce(item))
                    .collect::<Option<_>>()?,
            )),
            Self::String { .. } if value.is_string() => Some(value.clone()),
            Self::Number {
                integer: true,
                minimum,
                maximum,
            } => {
                let converted = match value {
                    Value::Number(_) => value.clone(),
                    Value::String(text)
                        if text
                            .bytes()
                            .all(|byte| byte.is_ascii_digit() || byte == b'-') =>
                    {
                        Value::Number(Number::from(text.parse::<i64>().ok()?))
                    }
                    _ => return None,
                };
                let node = Self::Number {
                    integer: true,
                    minimum: minimum.clone(),
                    maximum: maximum.clone(),
                };
                node.check(&converted).then_some(converted)
            }
            Self::Number { .. } if value.is_number() => self.check(value).then_some(value.clone()),
            Self::Boolean if value.is_boolean() => Some(value.clone()),
            Self::Null if value.is_null() => Some(Value::Null),
            _ => None,
        }
    }

    fn check(&self, value: &Value) -> bool {
        match self {
            Self::Object {
                required,
                properties,
            } => {
                let Some(object) = value.as_object() else {
                    return false;
                };
                if required.iter().any(|key| !object.contains_key(key)) {
                    return false;
                }
                object
                    .iter()
                    .all(|(key, item)| properties.get(key).is_some_and(|schema| schema.check(item)))
            }
            Self::Array { items } => value
                .as_array()
                .is_some_and(|values| values.iter().all(|item| items.check(item))),
            Self::String { min, max } => {
                let Some(text) = value.as_str() else {
                    return false;
                };
                let length = text.chars().count();
                min.is_none_or(|limit| length >= limit) && max.is_none_or(|limit| length <= limit)
            }
            Self::Number {
                integer,
                minimum,
                maximum,
            } => {
                let Some(number) = value.as_number() else {
                    return false;
                };
                (!*integer || js::is_js_integer(value))
                    && minimum.as_ref().is_none_or(|limit| {
                        js::number_cmp(number, limit).is_some_and(|order| !order.is_lt())
                    })
                    && maximum.as_ref().is_none_or(|limit| {
                        js::number_cmp(number, limit).is_some_and(|order| !order.is_gt())
                    })
            }
            Self::Boolean => value.is_boolean(),
            Self::Null => value.is_null(),
        }
    }
}

pub(crate) fn build(schema: &Value, draft: Draft, enabled: bool) -> Option<FastSchema> {
    if !enabled || draft == Draft::Draft7 {
        return None;
    }
    Some(FastSchema {
        root: build_node(schema)?,
    })
}

fn build_node(schema: &Value) -> Option<FastNode> {
    let object = schema.as_object()?;
    match object.get("type")?.as_str()? {
        "object" => build_object(object),
        "array" => build_array(object),
        "string" => build_string(object),
        "number" | "integer" => build_number(object, object["type"] == "integer"),
        "boolean" => accept_keys(object, &["type"]).then_some(FastNode::Boolean),
        "null" => accept_keys(object, &["type"]).then_some(FastNode::Null),
        _ => None,
    }
}

fn build_object(schema: &Map<String, Value>) -> Option<FastNode> {
    if !accept_keys(
        schema,
        &["type", "properties", "required", "additionalProperties"],
    ) || schema.get("additionalProperties") != Some(&Value::Bool(false))
    {
        return None;
    }
    let properties = schema
        .get("properties")?
        .as_object()?
        .iter()
        .map(|(name, child)| Some((name.clone(), build_node(child)?)))
        .collect::<Option<HashMap<_, _>>>()?;
    let required = schema
        .get("required")?
        .as_array()?
        .iter()
        .map(|value| value.as_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>()?;
    Some(FastNode::Object {
        required,
        properties,
    })
}

fn build_array(schema: &Map<String, Value>) -> Option<FastNode> {
    if !accept_keys(schema, &["type", "items"]) {
        return None;
    }
    Some(FastNode::Array {
        items: Box::new(build_node(schema.get("items")?)?),
    })
}

fn build_string(schema: &Map<String, Value>) -> Option<FastNode> {
    if !accept_keys(schema, &["type", "minLength", "maxLength"]) {
        return None;
    }
    Some(FastNode::String {
        min: usize_limit(schema.get("minLength"))?,
        max: usize_limit(schema.get("maxLength"))?,
    })
}

fn build_number(schema: &Map<String, Value>, integer: bool) -> Option<FastNode> {
    if !accept_keys(schema, &["type", "minimum", "maximum"]) {
        return None;
    }
    let number = |key| schema.get(key).and_then(Value::as_number).cloned();
    Some(FastNode::Number {
        integer,
        minimum: number("minimum"),
        maximum: number("maximum"),
    })
}

fn usize_limit(value: Option<&Value>) -> Option<Option<usize>> {
    match value {
        None => Some(None),
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .map(Some),
        Some(_) => None,
    }
}

fn accept_keys(schema: &Map<String, Value>, allowed: &[&str]) -> bool {
    schema.keys().all(|key| allowed.contains(&key.as_str()))
}
