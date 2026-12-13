//! Pre-payload header options for chat adapters using Fetch-style inputs.

use http::header::HeaderName;
use reqwest::RequestBuilder;

#[cfg(any(feature = "provider-anthropic", feature = "provider-openai-chat"))]
use super::overlay_exact_header;
use super::{
    chat_identity_defaults, fetch_header_value, fill_identity_defaults, fill_opencode_session,
    is_protected_header, is_transport_header, opencode_session_option, provider_header_error,
    validate_pair,
};
use crate::callbacks::{NullableHeaderList, RequestCallbacks};
use crate::provider::{ModelInfo, ProviderError, ProviderErrorSummary, Request};
use crate::types::headers::{
    ProviderHeaders, fold_header, is_anthropic_beta_header, validate_model_headers_for_wire,
};

type Headers = Vec<(String, String)>;
type ManagedHeader = fn(&str) -> bool;

/// OpenAI and Anthropic overlay JavaScript object keys before the SDK reads
/// each surviving field. Gemini, Mistral and Pi Messages fold case first.
#[derive(Clone, Copy)]
pub(crate) enum OptionsOverlay {
    #[cfg(any(feature = "provider-anthropic", feature = "provider-openai-chat"))]
    Exact { anthropic_beta: bool },
    #[cfg(any(
        feature = "provider-gemini",
        feature = "provider-mistral",
        feature = "provider-pi-messages"
    ))]
    Folded,
}

impl OptionsOverlay {
    fn allows_anthropic_beta(self) -> bool {
        match self {
            #[cfg(any(feature = "provider-anthropic", feature = "provider-openai-chat"))]
            Self::Exact { anthropic_beta } => anthropic_beta,
            #[cfg(any(
                feature = "provider-gemini",
                feature = "provider-mistral",
                feature = "provider-pi-messages"
            ))]
            Self::Folded => false,
        }
    }

    fn protected_option(self, name: &str, managed: Option<ManagedHeader>) -> bool {
        protected_option(name, managed)
            && !(self.allows_anthropic_beta() && is_anthropic_beta_header(name))
    }

    fn overlay(self, fields: &mut NullableHeaderList, name: String, value: Option<String>) {
        match self {
            #[cfg(any(feature = "provider-anthropic", feature = "provider-openai-chat"))]
            Self::Exact { .. } => overlay_exact_header(fields, name, value),
            #[cfg(any(
                feature = "provider-gemini",
                feature = "provider-mistral",
                feature = "provider-pi-messages"
            ))]
            Self::Folded => fold_header(fields, name, value),
        }
    }
}

struct ChatHeaderOptions {
    defaults: NullableHeaderList,
    options: NullableHeaderList,
    identity_defaults: Headers,
    factory_session: Option<String>,
    overlay: OptionsOverlay,
    managed: Option<ManagedHeader>,
}

pub(crate) struct ChatHeaderPlan {
    input: Result<ChatHeaderInput, ProviderError>,
    #[cfg(feature = "provider-gemini")]
    uses_options: bool,
}

enum ChatHeaderInput {
    Assembled(Headers),
    Options(ChatHeaderOptions),
}

impl ProviderHeaders {
    pub(crate) fn prepare_chat_headers(
        &self,
        model: Option<&ModelInfo>,
        target: (&str, &str),
        route_headers: &[(String, String)],
        request: &Request,
        overlay: OptionsOverlay,
        managed: Option<ManagedHeader>,
    ) -> ChatHeaderPlan {
        let (provider, base_url) = target;
        let identity_defaults =
            chat_identity_defaults(request, provider, base_url, managed.is_some());
        let model_headers = model.map_or(&[][..], |model| model.headers.as_slice());
        let generated = opencode_session_option(request, base_url);
        let factory = request.callbacks.uses_opencode_factory();
        let factory_session = request
            .session_id
            .as_deref()
            .filter(|session| factory && !session.is_empty());
        let uses_options = !identity_defaults.is_empty()
            || generated.is_some()
            || factory
            || request.callbacks.uses_chat_header_options()
            || (overlay.allows_anthropic_beta()
                && (self
                    .configured()
                    .iter()
                    .chain(route_headers)
                    .any(|(name, _)| is_anthropic_beta_header(name))
                    || model_headers
                        .iter()
                        .any(|(name, _)| is_anthropic_beta_header(name))));
        let input = if uses_options {
            self.chat_options(
                model_headers,
                route_headers,
                request,
                generated,
                overlay,
                managed,
            )
            .map(|(defaults, options)| {
                ChatHeaderInput::Options(ChatHeaderOptions {
                    defaults,
                    options,
                    identity_defaults,
                    factory_session: factory_session.map(str::to_owned),
                    overlay,
                    managed,
                })
            })
        } else {
            self.merge_model_request(model_headers, route_headers, &request.extra_headers)
                .map(ChatHeaderInput::Assembled)
        };
        ChatHeaderPlan {
            input,
            #[cfg(feature = "provider-gemini")]
            uses_options,
        }
    }

    fn chat_options(
        &self,
        model: &[(String, Option<String>)],
        route: &[(String, String)],
        request: &Request,
        generated: Option<&str>,
        overlay: OptionsOverlay,
        managed: Option<ManagedHeader>,
    ) -> Result<(NullableHeaderList, NullableHeaderList), ProviderError> {
        let anthropic = overlay.allows_anthropic_beta();
        let wire = anthropic.then_some(crate::WireApi::AnthropicMessages);
        self.validate_configured_names_for_wire(wire)
            .map_err(provider_header_error)?;
        validate_model_headers_for_wire(model, wire).map_err(provider_header_error)?;
        crate::provider::validate_extra_headers(&request.extra_headers)?;
        for (name, value) in route {
            validate_pair(name, value).map_err(provider_header_error)?;
        }
        let calls = request.callbacks.chat_headers();
        if let Some((name, _)) = calls
            .iter()
            .find(|(name, _)| overlay.protected_option(name, managed))
        {
            return Err(ProviderError::RequestFailed(
                ProviderErrorSummary::sanitized(format!(
                    "chat option header '{name}' is reserved for provider-managed routing"
                )),
            ));
        }
        let mut defaults = NullableHeaderList::new();
        let mut options = NullableHeaderList::new();
        #[cfg(any(feature = "provider-anthropic", feature = "provider-openai-chat"))]
        let mut auth_options = NullableHeaderList::new();
        let models = request.callbacks.is_resolver_backed_chat();
        fill_opencode_session(&mut options, generated);

        #[cfg(any(feature = "provider-anthropic", feature = "provider-openai-chat"))]
        if models {
            for (name, value) in request.callbacks.chat_resolver_headers() {
                if overlay.protected_option(name, managed) {
                    return Err(ProviderError::RequestFailed(
                        ProviderErrorSummary::sanitized(format!(
                            "resolver header '{name}' is reserved"
                        )),
                    ));
                }
                overlay_exact_header(&mut auth_options, name.clone(), value.clone());
            }
        }
        for (name, value) in self.configured().iter().chain(route) {
            if !(anthropic && is_anthropic_beta_header(name)) {
                overlay.overlay(&mut defaults, name.clone(), Some(value.clone()));
            }
            if models && !overlay.protected_option(name, managed) {
                #[cfg(any(feature = "provider-anthropic", feature = "provider-openai-chat"))]
                if anthropic {
                    // Provider composition overlays exact spellings before
                    // Models merges auth with model and call options.
                    overlay_exact_header(&mut auth_options, name.clone(), Some(value.clone()));
                    continue;
                }
                fold_header(&mut options, name.clone(), Some(value.clone()));
            }
        }
        #[cfg(any(feature = "provider-anthropic", feature = "provider-openai-chat"))]
        for (name, value) in auth_options {
            fold_header(&mut options, name, value);
        }
        for (name, value) in model {
            overlay.overlay(&mut defaults, name.clone(), value.clone());
            if models && !overlay.protected_option(name, managed) {
                fold_header(&mut options, name.clone(), value.clone());
            }
        }
        #[cfg(any(feature = "provider-anthropic", feature = "provider-openai-chat"))]
        if models {
            for (name, value) in request.callbacks.chat_configured_model_headers() {
                if overlay.protected_option(name, managed) {
                    return Err(ProviderError::RequestFailed(
                        ProviderErrorSummary::sanitized(format!(
                            "configured model header '{name}' is reserved"
                        )),
                    ));
                }
                fold_header(&mut options, name.clone(), value.clone());
            }
        }
        for (name, value) in &request.extra_headers {
            if protected_option(name, managed) {
                // Existing transport/signing input remains outside the editable set.
                fold_header(&mut defaults, name.clone(), Some(value.clone()));
            } else if models {
                fold_header(&mut options, name.clone(), Some(value.clone()));
            } else {
                overlay.overlay(&mut options, name.clone(), Some(value.clone()));
            }
        }
        for (name, value) in calls {
            if models {
                fold_header(&mut options, name.clone(), value.clone());
            } else {
                overlay.overlay(&mut options, name.clone(), value.clone());
            }
        }
        Ok((defaults, options))
    }
}

impl ChatHeaderPlan {
    #[cfg(feature = "provider-gemini")]
    pub(crate) fn uses_options(&self) -> bool {
        self.uses_options
    }

    pub(crate) async fn resolve(
        self,
        callbacks: &RequestCallbacks,
    ) -> Result<ChatHeaders, ProviderError> {
        match self.input? {
            ChatHeaderInput::Assembled(fields) => Ok(ChatHeaders {
                fields,
                managed: None,
                admission: None,
                fetch: false,
                #[cfg(feature = "provider-anthropic")]
                anthropic_beta: AnthropicBetaHeaders::default(),
            }),
            ChatHeaderInput::Options(input) => input.resolve(callbacks).await,
        }
    }
}

impl ChatHeaderOptions {
    async fn resolve(self, callbacks: &RequestCallbacks) -> Result<ChatHeaders, ProviderError> {
        let mut options = callbacks.transform_chat_headers(self.options).await?;
        if let Some((name, _)) = options
            .iter()
            .find(|(name, _)| self.overlay.protected_option(name, self.managed))
        {
            return Err(ProviderError::CallbackPhase(
                ProviderErrorSummary::sanitized(format!(
                    "header transform output touches the protected header '{name}'"
                )),
            ));
        }
        fill_opencode_session(&mut options, self.factory_session.as_deref());
        #[cfg(feature = "provider-anthropic")]
        let mut anthropic_beta = AnthropicBetaHeaders::default();
        #[cfg(feature = "provider-anthropic")]
        if self.overlay.allows_anthropic_beta() {
            // Models folds model and call options before the transform.
            // The original model field survives in the adapter defaults.
            anthropic_beta.configured = anthropic_beta_option(&options)
                .or_else(|| anthropic_beta_option(&self.defaults))
                .map(|value| value.map(str::to_owned));
        }
        let mut entries = match self.overlay {
            #[cfg(any(feature = "provider-anthropic", feature = "provider-openai-chat"))]
            OptionsOverlay::Exact { .. } => {
                let mut defaults = self.defaults;
                for (name, value) in options {
                    overlay_exact_header(&mut defaults, name, value);
                }
                defaults
            }
            #[cfg(any(
                feature = "provider-gemini",
                feature = "provider-mistral",
                feature = "provider-pi-messages"
            ))]
            OptionsOverlay::Folded => {
                let mut folded = NullableHeaderList::new();
                for (name, value) in self.defaults.into_iter().chain(options) {
                    fold_header(&mut folded, name, value);
                }
                folded
            }
        };
        fill_identity_defaults(&mut entries, self.identity_defaults);
        #[cfg(any(
            feature = "provider-gemini",
            feature = "provider-mistral",
            feature = "provider-pi-messages"
        ))]
        if matches!(self.overlay, OptionsOverlay::Folded) {
            // Folded adapters apply deletions before building Fetch headers.
            entries.retain(|(_, value)| value.is_some());
        }
        let mut final_fields = NullableHeaderList::new();
        let mut admission = None;
        for (name, value) in entries {
            #[cfg(feature = "provider-anthropic")]
            if self.overlay.allows_anthropic_beta() && is_anthropic_beta_header(&name) {
                let encoded = value.as_deref().and_then(fetch_header_value);
                if admission.is_none() && value.is_some() && encoded.is_none() {
                    admission = Some(invalid_header(&name));
                }
                anthropic_beta.fallback = encoded;
                continue;
            }
            if admission.is_none()
                && !protected_option(&name, self.managed)
                && (HeaderName::from_bytes(name.as_bytes()).is_err()
                    || value
                        .as_deref()
                        .is_some_and(|value| fetch_header_value(value).is_none()))
            {
                admission = Some(invalid_header(&name));
            }
            fold_header(&mut final_fields, name, value);
        }
        Ok(ChatHeaders {
            fields: final_fields
                .into_iter()
                .filter_map(|(name, value)| value.map(|value| (name, value)))
                .collect(),
            managed: self.managed,
            admission,
            fetch: true,
            #[cfg(feature = "provider-anthropic")]
            anthropic_beta,
        })
    }
}

pub(crate) struct ChatHeaders {
    fields: Headers,
    managed: Option<ManagedHeader>,
    admission: Option<ProviderError>,
    fetch: bool,
    #[cfg(feature = "provider-anthropic")]
    pub(crate) anthropic_beta: AnthropicBetaHeaders,
}

#[cfg(feature = "provider-anthropic")]
#[derive(Default)]
pub(crate) struct AnthropicBetaHeaders {
    pub(crate) configured: Option<Option<String>>,
    pub(crate) fallback: Option<http::HeaderValue>,
}

#[cfg(feature = "provider-anthropic")]
pub(crate) fn anthropic_beta_option(headers: &[(String, Option<String>)]) -> Option<Option<&str>> {
    headers
        .iter()
        .rfind(|(name, _)| is_anthropic_beta_header(name))
        .map(|(_, value)| value.as_deref())
}

impl ChatHeaders {
    pub(crate) async fn transform_assembled(
        mut self,
        callbacks: &RequestCallbacks,
        excluded: &[&str],
    ) -> Result<Self, ProviderError> {
        if excluded.is_empty() {
            self.fields = callbacks
                .apply_header_transform_with_policy(&self.fields, self.managed)
                .await?;
        } else {
            let (fixed, editable): (Headers, Headers) =
                self.fields.into_iter().partition(|(name, _)| {
                    excluded
                        .iter()
                        .any(|excluded| name.eq_ignore_ascii_case(excluded))
                });
            self.fields = fixed;
            self.fields.extend(
                callbacks
                    .apply_header_transform_with_policy(&editable, self.managed)
                    .await?,
            );
        }
        Ok(self)
    }

    pub(crate) fn apply(
        self,
        mut builder: RequestBuilder,
    ) -> Result<RequestBuilder, ProviderError> {
        if let Some(error) = self.admission {
            return Err(error);
        }
        for (name, value) in self.fields {
            builder = if self.fetch && !protected_option(&name, self.managed) {
                builder.header(
                    &name,
                    fetch_header_value(&value).ok_or_else(|| invalid_header(&name))?,
                )
            } else {
                builder.header(&name, &value)
            };
        }
        Ok(builder)
    }
}

fn protected_option(name: &str, managed: Option<ManagedHeader>) -> bool {
    is_protected_header(name)
        || managed.is_some_and(|managed| managed(name))
        || is_transport_header(name)
}

fn invalid_header(name: &str) -> ProviderError {
    ProviderError::RequestFailed(ProviderErrorSummary::sanitized(format!(
        "invalid chat header '{name}'"
    )))
}
