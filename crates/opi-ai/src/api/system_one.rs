//! TypeSafe System One direct adapter (task 20.46).
//!
//! Classification over TypeSafe's native System One protocol
//! (`POST <base>/systemone` with
//! `{model, state, questions}`). Public `bool` questions and answers map to
//! the wire-level `noul` type on both sides; choice and score questions keep
//! their type and criteria shape. Bearer auth, no default timeout (a fresh
//! body-inclusive per-attempt timeout only when the caller sets one), the
//! source retry policy with **two extra retries by default**
//! (`x-should-retry` override, 408/409/429/5xx/no-status retryable,
//! `retry-after-ms`/`retry-after` delays capped at 60 s unless configured),
//! and per-question typed answer parsing that validates only what the source
//! requires: record shape, wire type agreement, string choices and finite
//! numbers. A request with malformed answers was still billed, so its
//! reported usage survives the parsing failure. Usage prices chat-style
//! through the record's catalog tiers. TypeSafe image-capable models receive
//! named `assets` before the original state and the experimental image opt-in
//! header. OpenRouter image-capable models receive ordered `image_url` parts
//! before the original state. Image input on other routes is rejected before
//! dispatch. System One cannot apply `temperature`.
//!
//! The module also owns the shared System One transport core (pi
//! `SystemOneTransport`): every service that serves System One models —
//! the direct TypeSafe endpoint and the Cloudflare Workers AI REST
//! endpoint — supplies its URL, input format, request envelope and response
//! unwrap to the shared attempt loop and output parser.

use secrecy::ExposeSecret;
use serde::Deserialize;

use crate::api::ClassifierApi;
use crate::api::classifier_http::{ClassifierHttpPolicy, post_classifier_json};
use crate::api::shared::openrouter_usage::{
    OpenRouterUsageAccounting, apply_openrouter_billed_total,
};
use crate::auth::{AuthScheme, ResolvedAuth};
use crate::classifier::{
    ClassifierAnswer, ClassifierCall, ClassifierContext, ClassifierImageInput,
    ClassifierModelRecord, ClassifierResult, ClassifierStopReason,
};
use crate::http::HttpClient;
use crate::provider::{ProviderError, ProviderErrorSummary};
use crate::types::ApiId;

/// The exact pi classifier API identity this adapter serves.
pub const TYPESAFE_SYSTEM_ONE_API_ID: &str = "typesafe-system-one";

/// Default base URL for direct System One classification.
pub const TYPESAFE_SYSTEM_ONE_BASE_URL: &str = "https://api.typesafe.ai/v1";

/// Source label used in error messages.
const LABEL: &str = "System One API";

/// Typed native options of the TypeSafe System One adapter.
///
/// Mirrors the source `ClassifierOptions`: `temperature` divides answer
/// logits before normalization where an API can apply it — System One has no
/// temperature field, so the value stays typed but never reaches the wire —
/// and the retry policy defaults to two extra retries (the pi
/// `postClassifierRequest` default), unlike the image adapter's zero.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TypesafeSystemOneOptions {
    /// Logit divisor the adapter cannot apply (kept for seam parity; System
    /// One has no temperature field). Never serialized.
    pub temperature: Option<f64>,
    /// Extra retry attempts after the first failure. Defaults to `2`.
    pub max_retries: u32,
    /// Cap for server-requested retry delays in milliseconds; `None` uses
    /// the 60 s source default, `Some(0)` disables the cap.
    pub max_retry_delay_ms: Option<u64>,
}

/// The TypeSafe System One adapter: fixed `O = TypesafeSystemOneOptions`.
pub struct TypesafeSystemOneApi {
    http: HttpClient,
    record: ClassifierModelRecord,
    api_id: ApiId,
}

impl TypesafeSystemOneApi {
    /// Build the adapter over a shared [`HttpClient`] with its complete
    /// record.
    pub fn new(http: HttpClient, record: ClassifierModelRecord) -> Self {
        let api_id = record.api.clone();
        Self {
            http,
            record,
            api_id,
        }
    }
}

impl ClassifierApi<TypesafeSystemOneOptions> for TypesafeSystemOneApi {
    fn api_id(&self) -> &ApiId {
        &self.api_id
    }

    fn provider_id(&self) -> &str {
        &self.record.provider_id
    }

    fn complete_record(&self) -> &ClassifierModelRecord {
        &self.record
    }

    fn default_options(&self) -> TypesafeSystemOneOptions {
        TypesafeSystemOneOptions {
            temperature: None,
            max_retries: 2,
            max_retry_delay_ms: None,
        }
    }

    fn validate_request(
        &self,
        record: &ClassifierModelRecord,
        context: &ClassifierContext,
        options: &TypesafeSystemOneOptions,
        call: &ClassifierCall,
    ) -> Result<(), ProviderError> {
        self.validate_options(options)?;
        validate_system_one_request(record, context, call, LABEL, image_input(record))
    }

    fn classify_prepared<'a>(
        &'a self,
        record: ClassifierModelRecord,
        context: ClassifierContext,
        options: TypesafeSystemOneOptions,
        auth: ResolvedAuth,
        call: ClassifierCall,
    ) -> crate::api::ClassifierFuture<'a> {
        Box::pin(async move {
            let transport = SystemOneTransport {
                api_id: TYPESAFE_SYSTEM_ONE_API_ID,
                label: LABEL,
                url: format!("{}/systemone", record.base_url.trim_end_matches('/')),
                image_input: image_input(&record),
                send_image_opt_in_header: send_image_opt_in_header(&record),
                payload: |body| body,
                output: typesafe_output,
            };
            classify_over_system_one(
                self.http.client().clone(),
                record,
                context,
                SystemOneCoreOptions {
                    max_retries: options.max_retries,
                    max_retry_delay_ms: options.max_retry_delay_ms,
                },
                auth,
                call,
                transport,
            )
            .await
        })
    }
}

fn is_openrouter(record: &ClassifierModelRecord) -> bool {
    record.provider_id == "openrouter"
        || reqwest::Url::parse(&record.base_url).is_ok_and(|url| {
            url.host_str()
                .is_some_and(|host| host == "openrouter.ai" || host.ends_with(".openrouter.ai"))
        })
}

fn image_input(record: &ClassifierModelRecord) -> ClassifierImageInput {
    record
        .compat
        .as_ref()
        .and_then(|compat| compat.image_input)
        .unwrap_or_else(|| {
            if is_openrouter(record) {
                ClassifierImageInput::StateImageUrls
            } else {
                ClassifierImageInput::Assets
            }
        })
}

fn send_image_opt_in_header(record: &ClassifierModelRecord) -> bool {
    record
        .compat
        .as_ref()
        .and_then(|compat| compat.send_image_opt_in_header)
        .unwrap_or_else(|| !is_openrouter(record))
}

/// The curated default record for the TypeSafe classifier adapter.
///
/// The fallback is `typesafe/jev-latest`, with a 64,000-token context window,
/// text and image input and zero pricing. Registration can supply a complete record
/// with different metadata through [`ClassifierApi::complete_record`].
pub fn default_typesafe_classifier_record() -> ClassifierModelRecord {
    ClassifierModelRecord {
        headers: Vec::new(),
        input_limits: None,
        compat: Some(crate::classifier::ClassifierCompat {
            image_input: Some(ClassifierImageInput::Assets),
            send_image_opt_in_header: Some(true),
        }),
        provider_id: "typesafe".into(),
        id: "jev-latest".into(),
        name: "Jev".into(),
        api: ApiId::new(TYPESAFE_SYSTEM_ONE_API_ID),
        base_url: TYPESAFE_SYSTEM_ONE_BASE_URL.into(),
        input: vec![
            crate::classifier::ClassifierInputModality::Text,
            crate::classifier::ClassifierInputModality::Image,
        ],
        context_window: 64000,
        cost: Some(
            crate::model_info::ModelPricing::try_new(crate::stream::Pricing::default(), Vec::new())
                .expect("zero pricing is valid"),
        ),
    }
}

/// Encode validated input. Public `bool` questions use the `noul` wire type.
fn build_request_body(
    record: &ClassifierModelRecord,
    context: &ClassifierContext,
    image_input: ClassifierImageInput,
) -> serde_json::Value {
    let questions: serde_json::Map<String, serde_json::Value> = context
        .questions
        .iter()
        .map(|(id, question)| {
            let value = match question {
                crate::classifier::ClassifierQuestion::Choice {
                    instructions,
                    criteria,
                } => serde_json::json!({
                    "type": "choice",
                    "instructions": instructions,
                    "criteria": criteria,
                }),
                crate::classifier::ClassifierQuestion::Score {
                    instructions,
                    levels,
                } => serde_json::json!({
                    "type": "score",
                    "instructions": instructions,
                    "criteria": levels,
                }),
                crate::classifier::ClassifierQuestion::Bool {
                    instructions,
                    true_criteria,
                    false_criteria,
                } => serde_json::json!({
                    "type": "noul",
                    "instructions": instructions,
                    "criteria": { "true": true_criteria, "false": false_criteria },
                }),
            };
            (id.clone(), value)
        })
        .collect();
    let mut body = serde_json::json!({
        "model": record.id,
        "state": context.state,
        "questions": questions,
    });
    let Some(images) = context
        .images
        .as_deref()
        .filter(|images| !images.is_empty())
    else {
        return body;
    };
    match image_input {
        ClassifierImageInput::Assets => {
            let mut assets = serde_json::Map::new();
            let mut state = Vec::with_capacity(images.len() + 1);
            for (index, image) in images.iter().enumerate() {
                let name = format!("<image-{}>", index + 1);
                let format = if image.mime_type == "image/png" {
                    "png"
                } else {
                    "jpeg"
                };
                assets.insert(
                    name.clone(),
                    serde_json::json!({
                        "type": "image",
                        "format": format,
                        "data_base64": image.data,
                    }),
                );
                state.push(serde_json::Value::String(name));
            }
            state.push(context.state.clone());
            body["state"] = serde_json::Value::Array(state);
            body["assets"] = serde_json::Value::Object(assets);
        }
        ClassifierImageInput::Images => {
            body["images"] = serde_json::Value::Array(
                images
                    .iter()
                    .map(|image| {
                        serde_json::Value::String(format!(
                            "data:{};base64,{}",
                            image.mime_type, image.data
                        ))
                    })
                    .collect(),
            );
        }
        ClassifierImageInput::StateImageUrls => {
            let parts = images.iter().map(|image| {
                serde_json::json!({
                    "type": "image_url",
                    "image_url": {"url": format!("data:{};base64,{}", image.mime_type, image.data)},
                })
            });
            body["state"] =
                serde_json::Value::Array(parts.chain([context.state.clone()]).collect());
        }
    }
    body
}

/// Differences between services that serve System One models (the pi
/// `SystemOneTransport` shape): one shared conformance drives every System
/// One endpoint family.
pub(crate) struct SystemOneTransport {
    /// Exact classifier API identity this transport serves (the guard).
    pub api_id: &'static str,
    /// Service label used in error messages.
    pub label: &'static str,
    /// Absolute request URL.
    pub url: String,
    /// How the route encodes image input, when it supports images.
    pub image_input: ClassifierImageInput,
    /// Whether image requests add TypeSafe's experimental opt-in header.
    pub send_image_opt_in_header: bool,
    /// Wraps the System One wire request `{model, state, questions}` in the
    /// service's request envelope.
    pub payload: fn(serde_json::Value) -> serde_json::Value,
    /// Extracts the System One output `{answers, usage}` record from the
    /// service's response envelope; `Err` is the display message.
    pub output: fn(&serde_json::Value, &str) -> Result<serde_json::Value, String>,
}

/// Retry knobs every System One options struct contributes to the core.
pub(crate) struct SystemOneCoreOptions {
    /// Extra retry attempts after the first failure.
    pub max_retries: u32,
    /// Cap for server-requested retry delays; `None` uses the 60 s source
    /// default, `Some(0)` disables the cap.
    pub max_retry_delay_ms: Option<u64>,
}

pub(crate) fn validate_system_one_request(
    record: &ClassifierModelRecord,
    context: &ClassifierContext,
    call: &ClassifierCall,
    label: &str,
    image_input: ClassifierImageInput,
) -> Result<(), ProviderError> {
    if context
        .images
        .as_ref()
        .is_some_and(|images| !images.is_empty())
        && !record
            .input
            .contains(&crate::classifier::ClassifierInputModality::Image)
    {
        return Err(ProviderError::UnsupportedCapability(
            ProviderErrorSummary::sanitized(format!("{label} does not support image input")),
        ));
    }
    if let Some(images) = context
        .images
        .as_deref()
        .filter(|images| !images.is_empty())
        && image_input == ClassifierImageInput::Assets
        && let Some(image) = images
            .iter()
            .find(|image| !matches!(image.mime_type.as_str(), "image/png" | "image/jpeg"))
    {
        return Err(ProviderError::UnsupportedCapability(
            ProviderErrorSummary::sanitized(format!(
                "{label} accepts PNG and JPEG images for {}, got {}",
                record.id, image.mime_type
            )),
        ));
    }
    if let Some(images) = context
        .images
        .as_deref()
        .filter(|images| !images.is_empty())
        && image_input == ClassifierImageInput::Images
    {
        if images.len() > 4 {
            return Err(ProviderError::UnsupportedCapability(
                ProviderErrorSummary::sanitized(format!(
                    "{label} accepts at most 4 images for {}",
                    record.id
                )),
            ));
        }
        if let Some(image) = images.iter().find(|image| {
            !matches!(
                image.mime_type.as_str(),
                "image/png" | "image/jpeg" | "image/webp"
            )
        }) {
            return Err(ProviderError::UnsupportedCapability(
                ProviderErrorSummary::sanitized(format!(
                    "{label} accepts PNG, JPEG, and WebP images for {}, got {}",
                    record.id, image.mime_type
                )),
            ));
        }
    }
    crate::classifier::validate_classifier_request(record, context, call)
}

/// The shared System One attempt loop: guards, payload freeze, retries,
/// per-attempt timeouts and the shared output parser.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn classify_over_system_one(
    client: reqwest::Client,
    record: ClassifierModelRecord,
    context: ClassifierContext,
    options: SystemOneCoreOptions,
    auth: ResolvedAuth,
    mut call: ClassifierCall,
    transport: SystemOneTransport,
) -> ClassifierResult {
    call.callbacks = call.callbacks.for_call();
    if let Err(error) = validate_system_one_request(
        &record,
        &context,
        &call,
        transport.label,
        transport.image_input,
    ) {
        return failure_from_error(&record, &call, error);
    }
    let label = transport.label;
    // Pre-dispatch rejections: the transport guard, Bearer-only wire,
    // and unsupported callback families.
    if record.api.as_str() != transport.api_id {
        let message = format!("Unsupported classifier API: {}", record.api.as_str());
        return ClassifierResult::failure(
            &record,
            ClassifierStopReason::Error,
            ProviderError::Config(ProviderErrorSummary::sanitized(message.clone())),
            message,
        );
    }
    if auth.scheme != AuthScheme::Bearer {
        let message = format!("{label} requires Bearer auth scheme");
        return ClassifierResult::failure(
            &record,
            ClassifierStopReason::Error,
            ProviderError::Config(ProviderErrorSummary::sanitized(format!(
                "{label} requires Bearer auth scheme, got {:?}",
                auth.scheme
            ))),
            message,
        );
    }
    if call.callbacks.has_on_raw() || call.callbacks.has_header_transform() {
        let message = format!("{label} supports payload and response observers only");
        return ClassifierResult::failure(
            &record,
            ClassifierStopReason::Error,
            ProviderError::UnsupportedCapability(ProviderErrorSummary::sanitized(message.clone())),
            message,
        );
    }
    let image_headers = if context
        .images
        .as_deref()
        .is_some_and(|images| !images.is_empty())
        && transport.send_image_opt_in_header
    {
        vec![("TypeSafe-Danger-Zone-Images".to_owned(), "true".to_owned())]
    } else {
        Vec::new()
    };
    let headers = match crate::api::shared::headers::ProviderHeaders::default().merge_model_request(
        &record.headers,
        &image_headers,
        &call.extra_headers,
    ) {
        Ok(headers) => headers,
        Err(error) => return failure_from_error(&record, &call, error),
    };
    let url = transport.url;
    let telemetry = call.telemetry_context.clone();

    // Payload freeze and the wire attempt both observe the caller's frozen
    // telemetry section (AIR-054): the payload observer routes its
    // observation to the frozen parent/Dispatch exactly like the attempt.
    let attempt = async {
        let body =
            (transport.payload)(build_request_body(&record, &context, transport.image_input));
        let body = match call
            .callbacks
            .apply_payload_async(crate::callbacks::ORDINARY_PAYLOAD_VARIANT, body)
            .await
        {
            Ok(replaced) => replaced,
            Err(error) => return failure_from_error(&record, &call, error),
        };
        let acquired = post_classifier_json(
            || {
                let request = client
                    .post(&url)
                    .bearer_auth(auth.secret.expose_secret())
                    .json(&body);
                headers.iter().fold(request, |builder, (name, value)| {
                    builder.header(name, value)
                })
            },
            &call.cancel,
            call.timeout,
            Some(&call.callbacks),
            ClassifierHttpPolicy {
                label,
                max_retries: options.max_retries,
                max_retry_delay_ms: options.max_retry_delay_ms,
                retry_network_errors: true,
                gateway_timeout_explanation: None,
            },
        )
        .await;
        match acquired {
            Ok(parsed) => {
                parse_system_one_response(label, transport.output, &record, &context, &parsed)
            }
            Err(failure) => failure.into_result(&record, &call),
        }
    };

    match telemetry {
        Some(context) => context.instrument(attempt).await,
        None => attempt.await,
    }
}

fn failure_from_error(
    record: &ClassifierModelRecord,
    call: &ClassifierCall,
    error: ProviderError,
) -> ClassifierResult {
    if call.cancel.is_cancelled() {
        return ClassifierResult::failure(
            record,
            ClassifierStopReason::Aborted,
            ProviderError::Cancelled,
            "Request aborted".to_owned(),
        );
    }
    let message = error.to_string();
    ClassifierResult::failure(record, ClassifierStopReason::Error, error, message)
}

/// The direct TypeSafe endpoint returns the System One output unwrapped:
/// any JSON object is the output record itself.
fn typesafe_output(body: &serde_json::Value, label: &str) -> Result<serde_json::Value, String> {
    if body.is_object() {
        Ok(body.clone())
    } else {
        Err(format!("{label} returned an unexpected response"))
    }
}

/// Parse the System One response: the transport unwraps its envelope,
/// usage is set before answers (a request with malformed answers was still
/// billed), and every known question must have a type-matching answer.
fn parse_system_one_response(
    label: &str,
    output: fn(&serde_json::Value, &str) -> Result<serde_json::Value, String>,
    record: &ClassifierModelRecord,
    context: &ClassifierContext,
    parsed: &serde_json::Value,
) -> ClassifierResult {
    let parsed = match output(parsed, label) {
        Ok(output) => output,
        Err(message) => {
            return ClassifierResult::failure(
                record,
                ClassifierStopReason::Error,
                ProviderError::StreamError(ProviderErrorSummary::sanitized(message.clone())),
                message,
            );
        }
    };

    let mut result = ClassifierResult::in_progress(record);

    result.response_id = parsed["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    // Charge and response facts survive malformed answers.
    let reported = parsed.get("usage");
    if let Some(usage) = crate::classifier::parse_classifier_usage(reported) {
        result.cost = crate::classifier::cost_for_usage(record, &usage);
        if is_openrouter(record)
            && let Some(billing) =
                reported.and_then(|raw| OpenRouterUsageAccounting::deserialize(raw).ok())
        {
            let mut breakdown = result.cost.unwrap_or_default();
            apply_openrouter_billed_total(&mut breakdown, &billing);
            if breakdown.total_from_provider {
                result.cost = Some(breakdown);
            }
        }
        result.usage = Some(usage);
    }

    let answers = match parsed.get("answers").filter(|answers| answers.is_object()) {
        Some(answers) => answers,
        None => {
            result.stop_reason = ClassifierStopReason::Error;
            result.error_message = Some(format!("{label} returned an unexpected response"));
            result.error = Some(ProviderError::StreamError(ProviderErrorSummary::sanitized(
                format!("{label} returned an unexpected response"),
            )));
            return result;
        }
    };

    for (id, question) in &context.questions {
        let parse = match answers.get(id) {
            Some(answer) => parse_answer(label, answer, question, id),
            None => Err(format!("{label} did not return an answer for {id}")),
        };
        match parse {
            Ok(answer) => {
                result.answers.insert(id.clone(), answer);
            }
            Err(message) => {
                // Source catch semantics: answers clear, billed usage stays.
                result.answers.clear();
                result.stop_reason = ClassifierStopReason::Error;
                result.error_message = Some(message.clone());
                result.error = Some(ProviderError::StreamError(ProviderErrorSummary::sanitized(
                    message,
                )));
                return result;
            }
        }
    }

    result
}

/// pi `requiredNumber`: a finite number or an error naming the field.
fn required_number(
    label: &str,
    value: Option<&serde_json::Value>,
    field: &str,
) -> Result<f64, String> {
    value
        .and_then(serde_json::Value::as_f64)
        .filter(|number| number.is_finite())
        .ok_or_else(|| format!("{label} returned an invalid {field}"))
}

/// Parse one typed answer against its question, validating only what the
/// source requires (shape, wire type, string choice, finite numbers).
fn parse_answer(
    label: &str,
    answer: &serde_json::Value,
    question: &crate::classifier::ClassifierQuestion,
    id: &str,
) -> Result<ClassifierAnswer, String> {
    if !answer.is_object() {
        return Err(format!("{label} did not return an answer for {id}"));
    }
    let wire_type = answer.get("type").and_then(serde_json::Value::as_str);
    match question {
        crate::classifier::ClassifierQuestion::Choice { criteria, .. } => {
            if wire_type != Some("choice") {
                return Err(format!("{label} did not return a choice answer for {id}"));
            }
            let choice = answer
                .get("choice")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| format!("{label} did not return a choice answer for {id}"))?
                .to_owned();
            let probabilities_raw = answer.get("probabilities");
            if !probabilities_raw.is_some_and(|probabilities| probabilities.is_object()) {
                return Err(format!("{label} returned invalid probabilities for {id}"));
            }
            let mut probabilities = std::collections::BTreeMap::new();
            for (key, probability) in probabilities_raw
                .expect("checked object")
                .as_object()
                .expect("checked object")
            {
                let field = if criteria.get(key).is_some() {
                    format!("probability for {id}.{key}")
                } else {
                    format!("probability for {id}")
                };
                let value = required_number(label, Some(probability), &field)?;
                probabilities.insert(key.clone(), value);
            }
            let confidence = required_number(
                label,
                answer.get("confidence"),
                &format!("confidence for {id}"),
            )?;
            Ok(ClassifierAnswer::Choice {
                choice,
                probabilities,
                confidence,
            })
        }
        crate::classifier::ClassifierQuestion::Score { .. } => {
            if wire_type != Some("score") {
                return Err(format!("{label} did not return a score answer for {id}"));
            }
            let score = required_number(label, answer.get("score"), &format!("score for {id}"))?;
            let confidence = required_number(
                label,
                answer.get("confidence"),
                &format!("confidence for {id}"),
            )?;
            Ok(ClassifierAnswer::Score { score, confidence })
        }
        crate::classifier::ClassifierQuestion::Bool { .. } => {
            if wire_type != Some("noul") {
                return Err(format!("{label} did not return a bool answer for {id}"));
            }
            let probability =
                required_number(label, answer.get("noul"), &format!("probability for {id}"))?;
            Ok(ClassifierAnswer::Bool { probability })
        }
    }
}
