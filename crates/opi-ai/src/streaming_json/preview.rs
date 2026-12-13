use std::sync::Arc;

use serde::Serialize;
use serde::ser::{SerializeMap, SerializeSeq};
use serde_json::Value;

use super::text::{DraftPrefix, DraftText};

#[derive(Debug, Clone)]
pub(crate) enum ArgumentPreview {
    #[cfg(any(
        feature = "provider-anthropic",
        feature = "provider-bedrock",
        feature = "provider-openai-responses-shared"
    ))]
    Raw(DraftPrefix, &'static str),
    #[cfg(feature = "provider-openai-responses-shared")]
    StringObject(DraftPrefix, &'static str, Arc<DecodedStringField>),
    Json(Arc<PreviewValue>),
}

/// The semantic string retained alongside its existing encoded preview.
#[cfg(feature = "provider-openai-responses-shared")]
#[derive(Debug)]
pub(crate) struct DecodedStringField {
    pub(crate) key: String,
    pub(crate) value: DraftPrefix,
}

impl ArgumentPreview {
    pub(crate) fn same_snapshot(&self, other: &Self) -> bool {
        match (self, other) {
            #[cfg(any(
                feature = "provider-anthropic",
                feature = "provider-bedrock",
                feature = "provider-openai-responses-shared"
            ))]
            (Self::Raw(left, left_suffix), Self::Raw(right, right_suffix)) => {
                left_suffix == right_suffix && left.same_snapshot(right)
            }
            #[cfg(feature = "provider-openai-responses-shared")]
            (
                Self::StringObject(left, left_suffix, _),
                Self::StringObject(right, right_suffix, _),
            ) => left_suffix == right_suffix && left.same_snapshot(right),
            (Self::Json(left), Self::Json(right)) => Arc::ptr_eq(left, right),
            #[cfg(any(
                feature = "provider-anthropic",
                feature = "provider-bedrock",
                feature = "provider-openai-responses-shared"
            ))]
            _ => false,
        }
    }

    pub(crate) fn materialize(&self) -> String {
        let mut output = String::new();
        self.refresh_into(None, &mut output);
        output
    }

    fn refresh_into(&self, previous: Option<&Self>, output: &mut String) {
        match (self, previous) {
            #[cfg(any(
                feature = "provider-anthropic",
                feature = "provider-bedrock",
                feature = "provider-openai-responses-shared"
            ))]
            (Self::Raw(text, suffix), previous) => {
                let previous = match previous {
                    Some(Self::Raw(old, _)) => Some(old),
                    _ => None,
                };
                text.refresh_into(previous, suffix, output);
            }
            #[cfg(feature = "provider-openai-responses-shared")]
            (Self::StringObject(text, suffix, _), _) => text.materialize_into(suffix, output),
            (Self::Json(value), _) => {
                *output = serde_json::to_string(value.as_ref())
                    .expect("JSON preview serializes to UTF-8");
            }
        }
    }
}

pub(crate) type StringFieldTransform = fn(&str, &str, usize) -> Option<String>;

#[derive(Default)]
pub(crate) struct MappedPreview {
    pub(crate) text: String,
    // The preceding raw preview, or its decoded field when using the field
    // transform. It is private even when both event views are retained.
    source: String,
    #[cfg(feature = "provider-openai-responses-shared")]
    verbatim: bool,
}

impl MappedPreview {
    pub(crate) fn update(
        &mut self,
        preview: &ArgumentPreview,
        previous: Option<&ArgumentPreview>,
        transform: &mut impl FnMut(&str) -> String,
        field_transform: Option<StringFieldTransform>,
    ) {
        #[cfg(feature = "provider-openai-responses-shared")]
        if let (ArgumentPreview::StringObject(encoded, suffix, field), Some(transform)) =
            (preview, field_transform)
        {
            let (old_encoded, old_decoded) = match previous {
                Some(ArgumentPreview::StringObject(encoded, _, field)) => {
                    (self.verbatim.then_some(encoded), Some(field))
                }
                _ => (None, None),
            };
            let old_field = old_decoded.filter(|old| old.key == field.key);
            let unchanged =
                field
                    .value
                    .refresh_into(old_field.map(|old| &old.value), "", &mut self.source);
            let replacement = transform(
                &field.key,
                &self.source,
                if self.verbatim { unchanged } else { 0 },
            );
            if let Some(value) = replacement {
                self.text = serde_json::json!({(&field.key): value}).to_string();
                self.verbatim = false;
            } else {
                encoded.refresh_into(old_encoded, suffix, &mut self.text);
                self.verbatim = true;
            }
            return;
        }
        #[cfg(not(feature = "provider-openai-responses-shared"))]
        let _ = field_transform;
        preview.refresh_into(previous, &mut self.source);
        self.text = transform(&self.source);
        if matches!(preview, ArgumentPreview::Json(_)) {
            // Structured previews are serialized from their tree each time.
            // Keeping this input would add a full string to every tool slot.
            self.source = String::new();
        }
        #[cfg(feature = "provider-openai-responses-shared")]
        {
            self.verbatim = false;
        }
    }
}

#[derive(Debug)]
pub(crate) enum PreviewValue {
    Scalar(Value),
    String(DraftPrefix),
    Object(Vec<(String, Self)>),
    Array(Vec<Self>),
}

impl PreviewValue {
    pub(super) fn to_value(&self) -> Value {
        match self {
            Self::Scalar(value) => value.clone(),
            Self::String(text) => Value::String(text.materialize()),
            Self::Object(members) => Value::Object(
                members
                    .iter()
                    .map(|(key, value)| (key.clone(), value.to_value()))
                    .collect(),
            ),
            Self::Array(items) => Value::Array(items.iter().map(Self::to_value).collect()),
        }
    }
}

impl Serialize for PreviewValue {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Scalar(value) => value.serialize(serializer),
            Self::String(text) => serializer.serialize_str(&text.materialize()),
            Self::Object(members) => {
                let mut map = serializer.serialize_map(Some(members.len()))?;
                for (key, value) in members {
                    map.serialize_entry(key, value)?;
                }
                map.end()
            }
            Self::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for value in items {
                    seq.serialize_element(value)?;
                }
                seq.end()
            }
        }
    }
}

/// Decode each UTF-16 unit once. A high surrogate at a delta boundary may
/// complete later. An invalid pair makes this string unpublishable.
#[derive(Debug, Default)]
pub(super) struct ParsedText {
    text: DraftText,
    high_surrogate: Option<u16>,
    invalid: bool,
}

impl ParsedText {
    pub(super) fn append(&mut self, units: &[u16], mut changes: Option<&mut String>) {
        for &unit in units {
            let code = if let Some(high) = self.high_surrogate.take() {
                if !(0xdc00..=0xdfff).contains(&unit) {
                    self.invalid = true;
                    return;
                }
                0x10000 + ((u32::from(high) - 0xd800) << 10) + (u32::from(unit) - 0xdc00)
            } else if (0xd800..=0xdbff).contains(&unit) {
                self.high_surrogate = Some(unit);
                continue;
            } else {
                u32::from(unit)
            };
            let Some(character) = char::from_u32(code) else {
                self.invalid = true;
                return;
            };
            self.text.append(character.encode_utf8(&mut [0; 4]));
            if !self.invalid
                && let Some(text) = changes.as_deref_mut()
            {
                text.push(character);
            }
        }
    }

    pub(super) fn prefix(&self) -> Option<DraftPrefix> {
        (!self.invalid && self.high_surrogate.is_none()).then(|| self.text.prefix())
    }
}
