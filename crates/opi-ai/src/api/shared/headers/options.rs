use crate::callbacks::NullableHeaderList;
use crate::provider::Request;
pub(crate) use crate::types::headers::is_transport_header;

const OPENCODE_SESSION_HEADER: &str = "x-opencode-session";

pub(crate) fn opencode_session_option<'a>(request: &'a Request, base_url: &str) -> Option<&'a str> {
    let session = request.session_id.as_deref().filter(|id| !id.is_empty())?;
    (request.callbacks.is_resolver_backed_chat()
        && (request.callbacks.is_opencode_model_route()
            || url::Url::parse(base_url).is_ok_and(|url| url.host_str() == Some("opencode.ai"))))
    .then_some(session)
}

pub(crate) fn fill_opencode_session(headers: &mut NullableHeaderList, session: Option<&str>) {
    if let Some(session) = session.filter(|id| !id.is_empty())
        && !headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(OPENCODE_SESSION_HEADER))
    {
        headers.push((OPENCODE_SESSION_HEADER.to_owned(), Some(session.to_owned())));
    }
}

pub(crate) fn fill_identity_defaults(
    headers: &mut NullableHeaderList,
    defaults: Vec<(String, String)>,
) {
    for (name, value) in defaults {
        if !headers
            .iter()
            .any(|(existing, _)| existing.eq_ignore_ascii_case(&name))
        {
            headers.push((name, Some(value)));
        }
    }
}

pub(crate) fn chat_identity_defaults(
    request: &Request,
    provider: &str,
    base_url: &str,
    use_sdk_default: bool,
) -> Vec<(String, String)> {
    if let Some(identity) = request.callbacks.client_identity.as_deref() {
        identity.headers(provider, base_url)
    } else if use_sdk_default {
        crate::identity::ClientIdentity::default().headers(provider, base_url)
    } else {
        Vec::new()
    }
}

#[cfg(any(
    feature = "provider-anthropic",
    feature = "provider-openai-chat",
    feature = "provider-openai-responses"
))]
pub(crate) fn overlay_exact_header(
    headers: &mut NullableHeaderList,
    name: String,
    value: Option<String>,
) {
    if let Some((_, prior)) = headers.iter_mut().find(|(prior, _)| *prior == name) {
        *prior = value;
    } else {
        headers.push((name, value));
    }
}

// Fetch Header values are ByteStrings.
pub(crate) fn fetch_header_value(value: &str) -> Option<http::HeaderValue> {
    let value = value.trim_matches(['\t', '\n', '\r', ' ']);
    if value.is_ascii() {
        return http::HeaderValue::from_str(value).ok();
    }
    let bytes: Option<Vec<_>> = value
        .chars()
        .map(|c| u8::try_from(u32::from(c)).ok())
        .collect();
    http::HeaderValue::from_bytes(&bytes?).ok()
}
