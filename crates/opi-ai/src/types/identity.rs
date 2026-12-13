//! API identities preserve their existing exact matching rules.

use std::sync::Arc;

/// Exact, caller-chosen chat API identity.
///
/// Preserves the exact string identity (no normalization, length, or grammar
/// rules); two instances agree on an ApiId only when the strings are equal.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ApiId(Arc<str>);

impl ApiId {
    /// Wrap an API identity string.
    pub fn new(id: impl Into<String>) -> Self {
        Self(Arc::from(id.into()))
    }

    /// The exact identity string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl serde::Serialize for ApiId {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> serde::Deserialize<'de> for ApiId {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(Self::new)
    }
}

/// Assistant response API family or exact caller-defined identity.
#[non_exhaustive]
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ApiKind {
    Anthropic,
    OpenAi,
    Google,
    Mistral,
    /// An exact application-defined API ID. This does not establish a known
    /// wire for native replay.
    Custom(ApiId),
}

impl ApiKind {
    pub(crate) fn for_wire(wire: super::model::WireApi) -> Self {
        use super::model::WireApi;

        match wire {
            WireApi::AnthropicMessages | WireApi::BedrockConverseStream => Self::Anthropic,
            WireApi::GoogleGenerativeAi | WireApi::GoogleVertex => Self::Google,
            WireApi::MistralConversations => Self::Mistral,
            WireApi::OpenAiCompletions
            | WireApi::OpenAiResponses
            | WireApi::OpenAiCodexResponses
            | WireApi::PiMessages
            | WireApi::AzureOpenAiCompletions
            | WireApi::AzureOpenAiResponses => Self::OpenAi,
        }
    }
}
