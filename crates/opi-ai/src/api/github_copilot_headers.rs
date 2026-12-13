//! Request-dependent headers shared by the three GitHub Copilot chat wires.
//!
//! The public helpers work on the supplied message slice before protocol
//! replay or payload edits. They require no provider or transport feature.

use crate::message::Message;

#[cfg(any(
    feature = "provider-anthropic",
    feature = "provider-openai-chat",
    feature = "provider-openai-responses"
))]
use crate::errors::{ProviderError, ProviderErrorSummary};
#[cfg(any(
    feature = "provider-anthropic",
    feature = "provider-openai-chat",
    feature = "provider-openai-responses"
))]
use crate::{
    auth::{AuthScheme, ResolvedAuth},
    provider::Request,
};

const INITIATOR: &str = "X-Initiator";
const INTENT: &str = "Openai-Intent";
const VISION: &str = "Copilot-Vision-Request";

/// Copilot's classification of which side initiated the next model request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopilotInitiator {
    /// An empty history or a user turn.
    User,
    /// A system, assistant or tool-result turn.
    Agent,
}

impl CopilotInitiator {
    /// Value written to `X-Initiator`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
        }
    }
}

/// Classify the final supplied message. Empty history is user-initiated.
pub fn infer_copilot_initiator(messages: &[Message]) -> CopilotInitiator {
    match messages.last() {
        Some(Message::User(_)) | None => CopilotInitiator::User,
        Some(_) => CopilotInitiator::Agent,
    }
}

/// Scan all user and tool-result messages for image content.
pub fn has_copilot_vision_input(messages: &[Message]) -> bool {
    messages.iter().any(Message::has_input_image)
}

/// Build the dynamic header fields in their declaration order.
///
/// `has_images` explicitly controls whether the vision field is present. Use
/// [`has_copilot_vision_input`] for the standard history-based decision.
pub fn build_copilot_dynamic_headers(
    messages: &[Message],
    has_images: bool,
) -> Vec<(String, String)> {
    let mut headers = vec![
        (
            INITIATOR.into(),
            infer_copilot_initiator(messages).as_str().into(),
        ),
        (INTENT.into(), "conversation-edits".into()),
    ];
    if has_images {
        headers.push((VISION.into(), "true".into()));
    }
    headers
}

#[cfg(any(
    feature = "provider-anthropic",
    feature = "provider-openai-chat",
    feature = "provider-openai-responses"
))]
fn is_dynamic_header(name: &str) -> bool {
    [INITIATOR, INTENT, VISION]
        .iter()
        .any(|header| name.eq_ignore_ascii_case(header))
}

#[cfg(any(
    feature = "provider-anthropic",
    feature = "provider-openai-chat",
    feature = "provider-openai-responses"
))]
pub(super) fn is_github_copilot_managed_header(name: &str) -> bool {
    is_dynamic_header(name)
        || [
            "user-agent",
            "editor-version",
            "editor-plugin-version",
            "copilot-integration-id",
        ]
        .iter()
        .any(|header| name.eq_ignore_ascii_case(header))
}

/// Reject overrides of managed names and derive the route headers.
///
/// The adapters merge these values before request callbacks and dispatch.
#[cfg(any(
    feature = "provider-anthropic",
    feature = "provider-openai-chat",
    feature = "provider-openai-responses"
))]
pub(super) fn github_copilot_route_headers(
    request: &Request,
    provider_headers: &[(String, String)],
    route_headers: &[(String, String)],
    model_headers: &[(String, Option<String>)],
    native_system_messages: bool,
) -> Result<Vec<(String, String)>, ProviderError> {
    if let Some((name, _)) = request
        .extra_headers
        .iter()
        .find(|(name, _)| is_github_copilot_managed_header(name))
    {
        return Err(ProviderError::RequestFailed(
            ProviderErrorSummary::sanitized(format!(
                "request header '{name}' is reserved for GitHub Copilot"
            )),
        ));
    }
    if let Some(name) = provider_headers
        .iter()
        .chain(route_headers)
        .map(|(name, _)| name)
        .chain(model_headers.iter().map(|(name, _)| name))
        .find(|name| is_dynamic_header(name))
    {
        return Err(ProviderError::RequestFailed(
            ProviderErrorSummary::sanitized(format!(
                "header '{name}' is derived from the GitHub Copilot transcript"
            )),
        ));
    }

    let messages = request.context.messages();
    // Folding relocates system messages to the front. For the initiator only
    // the last non-system role matters when one exists. Dropping the trailing
    // system entries cannot change the vision scan. Leave replay (which may
    // remove failed turns or change image placement) to the wire adapter.
    let history = if !native_system_messages
        && let Some(last) = messages
            .iter()
            .rposition(|message| !matches!(message, Message::System(_)))
    {
        &messages[..=last]
    } else {
        messages
    };
    Ok(build_copilot_dynamic_headers(
        history,
        has_copilot_vision_input(history),
    ))
}

#[cfg(any(
    feature = "provider-anthropic",
    feature = "provider-openai-chat",
    feature = "provider-openai-responses"
))]
pub(super) fn project_copilot_auth(auth: &mut ResolvedAuth) {
    if matches!(auth.scheme, AuthScheme::ApiKey) {
        auth.scheme = AuthScheme::Bearer;
    }
}
