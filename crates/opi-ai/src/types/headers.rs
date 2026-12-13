//! Pure HTTP header syntax, reserved-name rules and provider header config.
//! No client, provider wire or I/O dependency.

use http::header::{HeaderMap, HeaderName, HeaderValue};
use std::collections::{BTreeMap, BTreeSet, btree_map::Entry};
use std::str::FromStr;

use crate::types::model::WireApi;

pub(crate) fn http_header_text(value: &HeaderValue) -> String {
    match value.to_str() {
        Ok(value) => value.to_owned(),
        Err(_) => value.as_bytes().iter().copied().map(char::from).collect(),
    }
}

/// Project HTTP headers to a Fetch-style string record. Names are lowercased,
/// repeated values are joined with comma and space, and `set-cookie` keeps its
/// last value. HTTP byte strings are decoded as Latin-1. To retain every field
/// or inspect cookie attributes, use the original headers or the raw response
/// callback pairs instead.
pub fn headers_to_record(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut record: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in headers {
        let text = http_header_text(value);
        let text = text.trim_matches([' ', '\t']);
        match record.entry(name.as_str().to_owned()) {
            Entry::Occupied(mut entry) if name != http::header::SET_COOKIE => {
                entry.get_mut().push_str(", ");
                entry.get_mut().push_str(text);
            }
            Entry::Occupied(mut entry) => {
                entry.insert(text.to_owned());
            }
            Entry::Vacant(entry) => {
                entry.insert(text.to_owned());
            }
        }
    }
    record
}

/// Canonical provider-managed names for shared admission and transforms.
/// Ordinary OpenAI Responses admits scoped affinity overrides at its
/// configured, model, and call boundaries. Anthropic Messages admits beta
/// at the configured, model, and nullable option boundaries.
pub(crate) const RESERVED_PROVIDER_HEADERS: &[&str] = &[
    "host",
    "authorization",
    "cf-aig-authorization",
    "x-api-key",
    "api-key",
    "anthropic-version",
    "anthropic-beta",
    "content-type",
    "chatgpt-account-id",
    "openai-beta",
    "session-id",
    "session_id",
    "x-client-request-id",
    "x-session-affinity",
    "x-initiator",
    "x-goog-api-key",
    "x-goog-user-project",
];

pub(crate) fn is_protected_header(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    RESERVED_PROVIDER_HEADERS.contains(&name.as_str())
        || name.starts_with("amz-sdk-")
        || name.starts_with("x-amz-")
}

pub(crate) fn is_responses_affinity_header(name: &str) -> bool {
    ["session-id", "x-client-request-id", "x-session-id"]
        .iter()
        .any(|affinity| name.eq_ignore_ascii_case(affinity))
}

pub(crate) fn is_anthropic_beta_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("anthropic-beta")
}

pub(crate) fn is_transport_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "cookie"
            | "cookie2"
            | "proxy-authorization"
            | "connection"
            | "content-length"
            | "transfer-encoding"
    )
}

pub(crate) fn fold_header(
    headers: &mut Vec<(String, Option<String>)>,
    name: String,
    value: Option<String>,
) {
    headers.retain(|(prior, _)| !prior.eq_ignore_ascii_case(&name));
    headers.push((name, value));
}

fn is_wire_header_option(name: &str, wire: Option<WireApi>) -> bool {
    match wire {
        Some(WireApi::OpenAiResponses) => is_responses_affinity_header(name),
        Some(WireApi::AnthropicMessages) => is_anthropic_beta_header(name),
        _ => false,
    }
}

pub(crate) fn validate_model_headers(
    headers: &[(String, Option<String>)],
) -> Result<(), ProviderHeadersError> {
    validate_model_headers_for_wire(headers, None)
}

pub(crate) fn validate_model_headers_for_wire(
    headers: &[(String, Option<String>)],
    wire: Option<WireApi>,
) -> Result<(), ProviderHeadersError> {
    for (name, value) in headers {
        validate_pair(name, value.as_deref().unwrap_or(""))?;
        if is_protected_header(name) && !is_wire_header_option(name, wire) {
            return Err(ProviderHeadersError::ReservedName(name.clone()));
        }
    }
    Ok(())
}

pub(crate) fn validate_pair(name: &str, value: &str) -> Result<(), ProviderHeadersError> {
    if name.trim().is_empty() {
        return Err(ProviderHeadersError::InvalidName(name.into()));
    }
    HeaderName::from_str(name).map_err(|_| ProviderHeadersError::InvalidName(name.into()))?;
    HeaderValue::from_str(value)
        .map_err(|_| ProviderHeadersError::InvalidValue { name: name.into() })?;
    Ok(())
}

/// Invalid provider-configured HTTP header.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ProviderHeadersError {
    #[error("invalid provider header name {0:?}")]
    InvalidName(String),
    #[error("invalid value for provider header '{name}'")]
    InvalidValue { name: String },
    #[error("provider header '{0}' is reserved for route-managed behavior")]
    ReservedName(String),
    #[error("duplicate provider header '{0}'")]
    DuplicateName(String),
}

/// Validated provider-configured HTTP headers.
///
/// This value belongs to the profile/configuration side of the seam. Wire
/// adapters add route-managed and per-request headers through their own merge
/// policy in `api::shared::headers`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderHeaders {
    configured: Vec<(String, String)>,
}

impl ProviderHeaders {
    /// Validate provider-configured header values and names.
    pub fn try_new(headers: Vec<(String, String)>) -> Result<Self, ProviderHeadersError> {
        Self::try_for_wire(headers, None)
    }

    /// Validate configured headers for an ordinary OpenAI Responses route.
    /// This admits explicit session affinity alongside ordinary headers.
    /// Shared header merging for other wires still rejects reserved names.
    pub fn try_for_openai_responses(
        headers: Vec<(String, String)>,
    ) -> Result<Self, ProviderHeadersError> {
        Self::try_for_wire(headers, Some(WireApi::OpenAiResponses))
    }

    /// Validate configured headers for an Anthropic Messages route.
    /// Admits `anthropic-beta` as a Models option. Other wires and shared
    /// header merging still reserve this name.
    pub fn try_for_anthropic_messages(
        headers: Vec<(String, String)>,
    ) -> Result<Self, ProviderHeadersError> {
        Self::try_for_wire(headers, Some(WireApi::AnthropicMessages))
    }

    fn try_for_wire(
        headers: Vec<(String, String)>,
        wire: Option<WireApi>,
    ) -> Result<Self, ProviderHeadersError> {
        let mut names = BTreeSet::new();
        for (name, value) in &headers {
            validate_pair(name, value)?;
            validate_configured_name(name, wire)?;
            let normalized = name.to_ascii_lowercase();
            if !names.insert(normalized) {
                return Err(ProviderHeadersError::DuplicateName(name.clone()));
            }
        }
        Ok(Self {
            configured: headers,
        })
    }

    /// Return the validated provider-configured header values.
    pub fn configured(&self) -> &[(String, String)] {
        &self.configured
    }

    /// Keep established transport and signing settings on the adapter and
    /// extract the editable options for the host's per-call configuration.
    pub fn into_chat_options(self) -> (Self, Vec<(String, String)>) {
        let (configured, options) = self.configured.into_iter().partition(|(name, _)| {
            is_transport_header(name)
                || (is_protected_header(name)
                    && !is_anthropic_beta_header(name)
                    && !is_responses_affinity_header(name))
        });
        (Self { configured }, options)
    }

    pub(crate) fn validate_shared_configured_names(&self) -> Result<(), ProviderHeadersError> {
        self.validate_configured_names_for_wire(None)
    }

    pub(crate) fn validate_configured_names_for_wire(
        &self,
        wire: Option<WireApi>,
    ) -> Result<(), ProviderHeadersError> {
        for (name, _) in self.configured() {
            validate_configured_name(name, wire)?;
        }
        Ok(())
    }
}

fn validate_configured_name(name: &str, wire: Option<WireApi>) -> Result<(), ProviderHeadersError> {
    if RESERVED_PROVIDER_HEADERS
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
        && !is_wire_header_option(name, wire)
    {
        return Err(ProviderHeadersError::ReservedName(name.to_owned()));
    }
    Ok(())
}
