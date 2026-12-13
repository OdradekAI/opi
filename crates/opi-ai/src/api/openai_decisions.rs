//! OpenAI's Decisions API.
//!
//! One `POST <base>/decisions` with `{model, input, questions}` per
//! classification (pi `openai-decisions`). The state is sent as JSON text;
//! with images the input becomes one user message with the state as
//! `input_text` followed by `input_image` data URLs, at most 128 of them.
//! Questions map to Decisions types: `choice` keeps its options (empty
//! descriptions stay off the wire), `score` keeps its levels and `bool`
//! becomes a `predicate` whose criteria meanings join the instructions —
//! predicates have no criteria field, and a System One `noul` and a
//! Decisions `predicate` are not interchangeable. Answers come back as an
//! array matched by name; refusals, missing answers, mistyped shapes and
//! non-finite required numbers are typed errors that keep the billed usage
//! (source-required validations only). Cached reads and writes are split
//! from the reported input total before applying the catalog price tiers.
//!
//! Cloudflare in front of `api.openai.com` answers 504 with an HTML page
//! when a request runs longer than about five seconds; retrying the same
//! input runs into it again, so 504 never retries and the failure explains
//! the gateway limit instead of surfacing the page. Everything else rides
//! the shared classifier retry policy: two extra retries by default,
//! Retry-After-aware capped delays and fresh per-attempt body-inclusive
//! timeouts. Response callbacks run after headers on each attempt, before
//! reading either a success or error body. Only OpenAI API keys work on this route: an empty key fails
//! typed before any request. `temperature` exists on the pi
//! `ClassifierOptions` type but the Decisions request never reads it, so
//! the typed options here carry the retry knobs only.

use std::collections::BTreeMap;

use crate::api::classifier_http::{
    AttemptFailure, ClassifierHttpPolicy, check_decision_auth, post_decision, required_number,
};
use crate::api::{ApiId, ClassifierApi, ClassifierFuture};
use crate::auth::ResolvedAuth;
use crate::classifier::{
    ClassifierAnswer, ClassifierCall, ClassifierContext, ClassifierImage, ClassifierModelRecord,
    ClassifierQuestion, ClassifierResult, ClassifierStopReason,
};
use crate::http::HttpClient;
use crate::provider::{ProviderError, ProviderErrorSummary};

/// Exact classifier API identity: pi `openai-decisions`.
pub const OPENAI_DECISIONS_API_ID: &str = "openai-decisions";

/// Default OpenAI base URL. The adapter posts to `decisions` under this root.
pub const OPENAI_DECISIONS_BASE_URL: &str = "https://api.openai.com/v1";

/// Source label used in error messages.
const LABEL: &str = "OpenAI Decisions";

/// The endpoint accepts at most this many image parts per request.
const MAX_IMAGES: usize = 128;

/// The 504 replacement message: the source explains the gateway limit
/// instead of surfacing Cloudflare's HTML page.
const GATEWAY_TIMEOUT_MESSAGE: &str = concat!(
    "OpenAI Decisions error (504): the request timed out at the gateway. ",
    "Very large inputs (above roughly 600K tokens) currently exceed its time limit."
);

/// Typed native options of the OpenAI Decisions adapter.
///
/// Mirrors the source `ClassifierOptions` shape: `temperature` stays on the
/// pi type but the Decisions request never reads it, and the retry policy
/// defaults to two extra retries.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenAiDecisionsOptions {
    /// Extra retry attempts after the first failure. Defaults to `2`.
    pub max_retries: u32,
    /// Cap for server-requested retry delays in milliseconds; `None` uses
    /// the 60 s source default, `Some(0)` disables the cap.
    pub max_retry_delay_ms: Option<u64>,
}

impl Default for OpenAiDecisionsOptions {
    fn default() -> Self {
        Self {
            max_retries: 2,
            max_retry_delay_ms: None,
        }
    }
}

/// The OpenAI Decisions adapter: fixed `O = OpenAiDecisionsOptions`.
pub struct OpenAiDecisionsApi {
    http: HttpClient,
    record: ClassifierModelRecord,
    api_id: ApiId,
}

impl OpenAiDecisionsApi {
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

impl ClassifierApi<OpenAiDecisionsOptions> for OpenAiDecisionsApi {
    fn api_id(&self) -> &ApiId {
        &self.api_id
    }

    fn provider_id(&self) -> &str {
        &self.record.provider_id
    }

    fn complete_record(&self) -> &ClassifierModelRecord {
        &self.record
    }

    fn default_options(&self) -> OpenAiDecisionsOptions {
        OpenAiDecisionsOptions::default()
    }

    fn validate_request(
        &self,
        record: &ClassifierModelRecord,
        context: &ClassifierContext,
        options: &OpenAiDecisionsOptions,
        call: &ClassifierCall,
    ) -> Result<(), ProviderError> {
        self.validate_options(options)?;
        crate::classifier::validate_classifier_request(record, context, call)?;
        if context
            .images
            .as_ref()
            .is_some_and(|images| images.len() > MAX_IMAGES)
        {
            return Err(ProviderError::UnsupportedCapability(
                ProviderErrorSummary::sanitized(format!(
                    "{LABEL} accepts at most {MAX_IMAGES} images, got {}",
                    context.images.as_ref().map_or(0, Vec::len)
                )),
            ));
        }
        Ok(())
    }

    fn classify_prepared<'a>(
        &'a self,
        record: ClassifierModelRecord,
        context: ClassifierContext,
        options: OpenAiDecisionsOptions,
        auth: ResolvedAuth,
        call: ClassifierCall,
    ) -> ClassifierFuture<'a> {
        Box::pin(async move {
            if let Err(error) = self.validate_request(&record, &context, &options, &call) {
                return AttemptFailure::local(error).into_result(&record, &call);
            }
            if let Err(failure) =
                check_decision_auth(LABEL, OPENAI_DECISIONS_API_ID, &record, &auth, &call)
            {
                return failure.into_result(&record, &call);
            }
            // The image cap rejects before any request, like the source
            // `wireInput`.
            let input = match wire_input(&context) {
                Ok(input) => input,
                Err(message) => {
                    return ClassifierResult::failure(
                        &record,
                        ClassifierStopReason::Error,
                        ProviderError::UnsupportedCapability(ProviderErrorSummary::sanitized(
                            message.clone(),
                        )),
                        message,
                    );
                }
            };
            // The array preserves the caller's declaration enumeration order.
            let questions: Vec<serde_json::Value> = context
                .questions
                .iter()
                .map(|(name, question)| wire_question(name, question))
                .collect();
            let body = serde_json::json!({
                "model": record.id,
                "input": input,
                "questions": questions,
            });
            let url = format!("{}/decisions", record.base_url.trim_end_matches('/'));
            let policy = ClassifierHttpPolicy {
                label: LABEL,
                max_retries: options.max_retries,
                max_retry_delay_ms: options.max_retry_delay_ms,
                retry_network_errors: true,
                gateway_timeout_explanation: Some(GATEWAY_TIMEOUT_MESSAGE),
            };
            match post_decision(&self.http, &record, &url, &auth, &call, body, policy).await {
                Ok(parsed) => parse_decisions_response(&record, &context, &parsed),
                Err(failure) => failure.into_result(&record, &call),
            }
        })
    }
}

/// Fallback Decisions record for `gpt-6-luna`, including its long-context
/// pricing tier.
pub fn default_decisions_classifier_record() -> ClassifierModelRecord {
    ClassifierModelRecord {
        headers: Vec::new(),
        input_limits: None,
        compat: None,
        provider_id: "openai".into(),
        id: "gpt-6-luna".into(),
        name: "GPT-6 Luna".into(),
        api: ApiId::new(OPENAI_DECISIONS_API_ID),
        base_url: OPENAI_DECISIONS_BASE_URL.into(),
        input: vec![
            crate::classifier::ClassifierInputModality::Text,
            crate::classifier::ClassifierInputModality::Image,
        ],
        context_window: 922_000,
        cost: Some(
            crate::model_info::ModelPricing::try_new(
                crate::stream::Pricing {
                    input_cost_per_mtok: 0.1,
                    ..crate::stream::Pricing::default()
                },
                vec![crate::model_info::PricingTier {
                    input_tokens_above: 272_000.into(),
                    pricing: crate::stream::Pricing {
                        input_cost_per_mtok: 0.2,
                        ..crate::stream::Pricing::default()
                    },
                }],
            )
            .expect("luna pricing is valid"),
        ),
    }
}

/// The request `input`: the state serialized to a JSON string, or one user
/// message with the state as `input_text` followed by the images as data
/// URLs. More than [`MAX_IMAGES`] images is a typed pre-request error.
fn wire_input(context: &ClassifierContext) -> Result<serde_json::Value, String> {
    let state = serde_json::to_string(&context.state).expect("a JSON value always serializes");
    let images: &[ClassifierImage] = context.images.as_deref().unwrap_or(&[]);
    if images.is_empty() {
        return Ok(serde_json::Value::String(state));
    }
    if images.len() > MAX_IMAGES {
        return Err(format!(
            "{LABEL} accepts at most {MAX_IMAGES} images, got {}",
            images.len()
        ));
    }
    let mut content = vec![serde_json::json!({ "type": "input_text", "text": state })];
    for image in images {
        content.push(serde_json::json!({
            "type": "input_image",
            "image_url": format!("data:{};base64,{}", image.mime_type, image.data),
        }));
    }
    Ok(serde_json::json!([{ "role": "user", "content": content }]))
}

/// One question in Decisions wire shape: `choice` keeps its options (empty
/// descriptions omitted), `score` its levels and `bool` becomes a
/// `predicate` whose criteria meanings join the instructions.
fn wire_question(name: &str, question: &ClassifierQuestion) -> serde_json::Value {
    match question {
        ClassifierQuestion::Choice {
            instructions,
            criteria,
        } => serde_json::json!({
            "type": "choice",
            "name": name,
            "instructions": instructions,
            "choices": criteria
                .iter()
                .map(|(value, description)| {
                    if description.is_empty() {
                        serde_json::json!({ "value": value })
                    } else {
                        serde_json::json!({ "value": value, "description": description })
                    }
                })
                .collect::<Vec<_>>(),
        }),
        ClassifierQuestion::Score {
            instructions,
            levels,
        } => serde_json::json!({
            "type": "score",
            "name": name,
            "instructions": instructions,
            "levels": levels
                .iter()
                .map(|level| serde_json::json!({ "label": level }))
                .collect::<Vec<_>>(),
        }),
        ClassifierQuestion::Bool { .. } => serde_json::json!({
            "type": "predicate",
            "name": name,
            "instructions": predicate_instructions(question),
        }),
    }
}

/// Predicate instructions with the meanings of true and false appended;
/// predicates have no criteria field.
fn predicate_instructions(question: &ClassifierQuestion) -> String {
    let ClassifierQuestion::Bool {
        instructions,
        true_criteria,
        false_criteria,
    } = question
    else {
        return question.instructions().to_owned();
    };
    let mut meanings = Vec::new();
    if !true_criteria.is_empty() {
        meanings.push(format!("True means: {true_criteria}"));
    }
    if !false_criteria.is_empty() {
        meanings.push(format!("False means: {false_criteria}"));
    }
    if meanings.is_empty() {
        instructions.clone()
    } else {
        format!("{instructions}\n\n{}", meanings.join("\n"))
    }
}

/// A choice answer's probabilities: `[{value, probability}]` entries keyed
/// by option value.
fn choice_probabilities(
    value: Option<&serde_json::Value>,
    label: &str,
    id: &str,
) -> Result<BTreeMap<String, f64>, String> {
    let Some(entries) = value.and_then(|value| value.as_array()) else {
        return Err(format!("{label} returned invalid probabilities for {id}"));
    };
    let mut probabilities = BTreeMap::new();
    for entry in entries {
        let Some(option) = entry.get("value").and_then(|value| value.as_str()) else {
            return Err(format!("{label} returned invalid probabilities for {id}"));
        };
        let probability = required_number(
            label,
            entry.get("probability"),
            &format!("probability for {id}.{option}"),
        )?;
        probabilities.insert(option.to_owned(), probability);
    }
    Ok(probabilities)
}

/// One wire answer parsed against its question; `Err` is the display
/// message. Source-required validations only.
fn parse_answer(
    label: &str,
    answer: &serde_json::Value,
    question: &ClassifierQuestion,
    id: &str,
) -> Result<ClassifierAnswer, String> {
    if answer.get("type").and_then(|kind| kind.as_str()) == Some("refusal") {
        return Err(format!("{label} refused to answer {id}"));
    }
    match question {
        ClassifierQuestion::Choice { .. } => {
            if answer.get("type").and_then(|kind| kind.as_str()) != Some("choice")
                || answer
                    .get("choice")
                    .and_then(|choice| choice.as_str())
                    .is_none()
            {
                return Err(format!("{label} did not return a choice answer for {id}"));
            }
            let probabilities = choice_probabilities(answer.get("probabilities"), label, id)?;
            let confidence = required_number(
                label,
                answer.get("confidence"),
                &format!("confidence for {id}"),
            )?;
            Ok(ClassifierAnswer::Choice {
                choice: answer["choice"].as_str().expect("checked above").to_owned(),
                probabilities,
                confidence,
            })
        }
        ClassifierQuestion::Score { .. } => {
            if answer.get("type").and_then(|kind| kind.as_str()) != Some("score") {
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
        ClassifierQuestion::Bool { .. } => {
            if answer.get("type").and_then(|kind| kind.as_str()) != Some("predicate") {
                return Err(format!(
                    "{label} did not return a predicate answer for {id}"
                ));
            }
            let probability = required_number(
                label,
                answer.get("probability"),
                &format!("probability for {id}"),
            )?;
            Ok(ClassifierAnswer::Bool { probability })
        }
    }
}

/// Parse a Decisions response body. Usage first: a request with malformed
/// or refused answers was still billed, so the reported usage and cost
/// survive every parse failure.
fn parse_decisions_response(
    record: &ClassifierModelRecord,
    context: &ClassifierContext,
    parsed: &serde_json::Value,
) -> ClassifierResult {
    let label = LABEL;
    if !parsed.is_object() {
        return unexpected_response(record);
    }

    let mut result = ClassifierResult::in_progress(record);

    // Usage first: a malformed-answers request keeps its billed usage.
    if let Some(usage) = crate::classifier::parse_classifier_usage(parsed.get("usage")) {
        // Chat-style tiered cost from the record's catalog pricing.
        result.cost = crate::classifier::cost_for_usage(record, &usage);
        result.usage = Some(usage);
    }

    // Answers ride as an array; each is matched to its question by name.
    let Some(answers) = parsed.get("answers").filter(|answers| answers.is_array()) else {
        result.stop_reason = ClassifierStopReason::Error;
        result.error_message = Some(format!("{label} returned an unexpected response"));
        result.error = Some(ProviderError::StreamError(ProviderErrorSummary::sanitized(
            format!("{label} returned an unexpected response"),
        )));
        return result;
    };
    let mut by_name: BTreeMap<&str, &serde_json::Value> = BTreeMap::new();
    for answer in answers.as_array().expect("checked above") {
        if let Some(name) = answer.get("name").and_then(|name| name.as_str()) {
            by_name.insert(name, answer);
        }
    }
    for (id, question) in &context.questions {
        let parse = match by_name.get(id.as_str()) {
            Some(answer) => parse_answer(label, answer, question, id),
            None => Err(format!("{label} did not return an answer for {id}")),
        };
        match parse {
            Ok(answer) => {
                result.answers.insert(id.clone(), answer);
            }
            Err(message) => {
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

fn unexpected_response(record: &ClassifierModelRecord) -> ClassifierResult {
    let message = format!("{LABEL} returned an unexpected response");
    ClassifierResult::failure(
        record,
        ClassifierStopReason::Error,
        ProviderError::StreamError(ProviderErrorSummary::sanitized(message.clone())),
        message,
    )
}
