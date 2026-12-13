//! The Pi 1.6.1 JSON classifier protocol at `POST <baseUrl>/decision`.
//!
//! Register a complete model with [`Models::register_classifier_api`](crate::models::Models::register_classifier_api)
//! and a Bearer resolver. Responses carry a map of typed answers. An invalid
//! answer clears the map while preserving any response ID and usage already
//! decoded from the response.

use std::collections::BTreeMap;

use serde_json::{Value, json};
use url::Url;

use super::classifier_http::{
    AttemptFailure, ClassifierHttpPolicy, check_decision_auth, post_decision, required_number,
};
use crate::api::{ApiId, ClassifierApi, ClassifierFuture};
use crate::auth::ResolvedAuth;
use crate::classifier::{
    ClassifierAnswer, ClassifierCall, ClassifierContext, ClassifierDeclarations,
    ClassifierModelRecord, ClassifierQuestion, ClassifierResult, ClassifierStopReason,
};
use crate::http::HttpClient;
use crate::provider::{ProviderError, ProviderErrorSummary};
use crate::stream::{CostBreakdown, Usage};

/// Exact classifier API identity for Pi Decision.
pub const PI_DECISION_API_ID: &str = crate::classifier::PI_DECISION_ID;
const LABEL: &str = "Pi Decision";

/// Native Pi Decision options used with `Models::classify_native`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiDecisionOptions {
    /// Session identifier sent as `options.sessionId`.
    pub session_id: Option<String>,
    /// Extra attempts after a retryable response or per-attempt timeout.
    pub max_retries: u32,
    /// Maximum server-requested delay, in milliseconds. Defaults to 60 s
    /// when omitted, and zero allows any server-requested delay.
    pub max_retry_delay_ms: Option<u64>,
}

impl Default for PiDecisionOptions {
    fn default() -> Self {
        Self {
            session_id: None,
            max_retries: 2,
            max_retry_delay_ms: None,
        }
    }
}

/// A classifier adapter for a Pi Decision gateway.
pub struct PiDecisionApi {
    http: HttpClient,
    record: ClassifierModelRecord,
    api_id: ApiId,
    gateway_origin: Option<String>,
}

impl PiDecisionApi {
    /// Build the adapter with the shared HTTP client and a complete model record.
    pub fn new(http: HttpClient, record: ClassifierModelRecord) -> Self {
        Self {
            http,
            record,
            api_id: ApiId::new(PI_DECISION_API_ID),
            gateway_origin: None,
        }
    }

    #[cfg(feature = "builtins")]
    pub(crate) fn bound_to_gateway(mut self, origin: &str) -> Self {
        self.gateway_origin = Some(origin.to_owned());
        self
    }

    fn request_endpoint(
        &self,
        record: &ClassifierModelRecord,
        context: &ClassifierContext,
        call: &ClassifierCall,
    ) -> Result<Url, ProviderError> {
        if record.api != self.api_id {
            return Err(ProviderError::Config(ProviderErrorSummary::sanitized(
                format!("Unsupported classifier API: {}", record.api.as_str()),
            )));
        }
        let endpoint = decision_endpoint(&record.base_url)?;
        if self
            .gateway_origin
            .as_ref()
            .is_some_and(|origin| *origin != endpoint.origin().ascii_serialization())
        {
            return Err(ProviderError::Config(
                ProviderErrorSummary::attested_static(
                    "Pi Decision base URL must use the registered Radius gateway origin",
                ),
            ));
        }
        crate::classifier::validate_classifier_request(record, context, call)?;
        Ok(endpoint)
    }
}

impl ClassifierApi<PiDecisionOptions> for PiDecisionApi {
    fn api_id(&self) -> &ApiId {
        &self.api_id
    }

    fn provider_id(&self) -> &str {
        &self.record.provider_id
    }

    fn complete_record(&self) -> &ClassifierModelRecord {
        &self.record
    }

    fn default_options(&self) -> PiDecisionOptions {
        PiDecisionOptions::default()
    }

    fn validate_request(
        &self,
        record: &ClassifierModelRecord,
        context: &ClassifierContext,
        _options: &PiDecisionOptions,
        call: &ClassifierCall,
    ) -> Result<(), ProviderError> {
        self.request_endpoint(record, context, call).map(|_| ())
    }

    fn classify_prepared<'a>(
        &'a self,
        record: ClassifierModelRecord,
        context: ClassifierContext,
        options: PiDecisionOptions,
        auth: ResolvedAuth,
        call: ClassifierCall,
    ) -> ClassifierFuture<'a> {
        Box::pin(async move {
            let url = match self.request_endpoint(&record, &context, &call) {
                Ok(url) => url,
                Err(error) => return AttemptFailure::local(error).into_result(&record, &call),
            };
            if let Err(failure) =
                check_decision_auth(LABEL, PI_DECISION_API_ID, &record, &auth, &call)
            {
                return failure.into_result(&record, &call);
            }
            let body = wire_request(&record, &context, options.session_id.as_deref());
            let policy = ClassifierHttpPolicy {
                label: LABEL,
                max_retries: options.max_retries,
                max_retry_delay_ms: options.max_retry_delay_ms,
                retry_network_errors: false,
                gateway_timeout_explanation: None,
            };
            match post_decision(
                &self.http,
                &record,
                url.as_str(),
                &auth,
                &call,
                body,
                policy,
            )
            .await
            {
                Ok(body) => parse_response(&record, &context, &body),
                Err(failure) => failure.into_result(&record, &call),
            }
        })
    }
}

fn decision_endpoint(base: &str) -> Result<Url, ProviderError> {
    Url::parse(&format!("{}/", base.trim_end_matches('/')))
        .ok()
        .filter(|url| {
            matches!(url.scheme(), "https" | "http")
                && url.has_host()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        })
        .and_then(|base| base.join("decision").ok())
        .ok_or_else(|| {
            ProviderError::Config(ProviderErrorSummary::attested_static(
                "invalid Pi Decision base URL",
            ))
        })
}

fn wire_request(
    record: &ClassifierModelRecord,
    context: &ClassifierContext,
    session_id: Option<&str>,
) -> Value {
    let questions: serde_json::Map<String, Value> = context.questions.iter().map(|(id, question)| {
        let (kind, criteria) = match question {
            ClassifierQuestion::Choice { criteria, .. } => ("choice", json!(criteria)),
            ClassifierQuestion::Score { levels, .. } => ("score", json!(levels)),
            ClassifierQuestion::Bool { true_criteria, false_criteria, .. } => (
                "bool", json!({"true": true_criteria, "false": false_criteria}),
            ),
        };
        (id.clone(), json!({"type": kind, "instructions": question.instructions(), "criteria": criteria}))
    }).collect();
    let mut wire_context = json!({"state": context.state});
    if let Some(images) = context
        .images
        .as_deref()
        .filter(|images| !images.is_empty())
    {
        wire_context["images"] = images
            .iter()
            .map(|image| json!({"type": "image", "data": image.data, "mimeType": image.mime_type}))
            .collect::<Vec<_>>()
            .into();
    }
    wire_context["questions"] = Value::Object(questions);
    let mut request = json!({"model": record.id, "context": wire_context});
    if let Some(session_id) = session_id {
        request["options"] = json!({"sessionId": session_id});
    }
    request
}

fn parse_response(
    record: &ClassifierModelRecord,
    context: &ClassifierContext,
    body: &Value,
) -> ClassifierResult {
    let mut result = ClassifierResult::in_progress(record);
    result.response_id = body["responseId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    if let Some((usage, cost)) = parse_usage(&body["usage"], record) {
        result.usage = Some(usage);
        result.cost = cost;
    }
    match parse_answers(&body["answers"], &context.questions) {
        Ok(answers) => result.answers = answers,
        Err(message) => {
            let summary = ProviderErrorSummary::sanitized(message);
            result.stop_reason = ClassifierStopReason::Error;
            result.error_message = Some(summary.as_str().to_owned());
            result.error = Some(ProviderError::StreamError(summary));
        }
    }
    result
}

fn parse_usage(
    value: &Value,
    record: &ClassifierModelRecord,
) -> Option<(Usage, Option<CostBreakdown>)> {
    if !value["input"].is_number() && !value["output"].is_number() {
        return None;
    }
    let count = |key: &str| {
        token_count(&value[key])
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or_default()
    };
    let mut usage = Usage::reported(
        count("input"),
        count("output"),
        count("cacheRead"),
        count("cacheWrite"),
        None,
        None,
    );
    usage.total_tokens =
        Some(token_count(&value["totalTokens"]).unwrap_or_else(|| usage.bucket_total_tokens()));

    let reported = &value["cost"];
    let non_negative = |field: &str| {
        reported[field]
            .as_f64()
            .filter(|n| n.is_finite() && *n >= 0.0)
            .unwrap_or_default()
    };
    let cost = if reported["total"].as_f64().is_some_and(f64::is_finite) {
        Some(CostBreakdown {
            input_cost: non_negative("input"),
            output_cost: non_negative("output"),
            cache_read_cost: non_negative("cacheRead"),
            cache_write_cost: non_negative("cacheWrite"),
            total: non_negative("total"),
            total_from_provider: reported["totalFromProvider"].as_bool().unwrap_or(true),
        })
    } else {
        crate::classifier::cost_for_usage(record, &usage)
    };
    usage.cost = cost.unwrap_or_default();
    Some((usage, cost))
}

fn token_count(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        let count = value.as_f64()?;
        (count >= 0.0 && count < u64::MAX as f64 && count.fract() == 0.0).then_some(count as u64)
    })
}

fn parse_answers(
    value: &Value,
    questions: &ClassifierDeclarations<ClassifierQuestion>,
) -> Result<BTreeMap<String, ClassifierAnswer>, String> {
    let answers = value
        .as_object()
        .ok_or_else(|| format!("{LABEL} returned an unexpected response"))?;
    questions
        .iter()
        .map(|(id, question)| {
            let answer = answers
                .get(id)
                .ok_or_else(|| format!("{LABEL} did not return an answer for {id}"))?;
            parse_answer(id, question, answer).map(|answer| (id.clone(), answer))
        })
        .collect()
}

fn parse_answer(
    id: &str,
    question: &ClassifierQuestion,
    answer: &Value,
) -> Result<ClassifierAnswer, String> {
    if !answer.is_object() {
        return Err(format!("{LABEL} returned an invalid answer for {id}"));
    }
    let kind = answer["type"].as_str();
    let confidence = || unit_interval(&answer["confidence"], &format!("confidence for {id}"));
    match question {
        ClassifierQuestion::Choice { criteria, .. } if kind == Some("choice") => {
            let choice = answer["choice"]
                .as_str()
                .ok_or_else(|| format!("{LABEL} did not return a choice answer for {id}"))?;
            if criteria.get(choice).is_none() {
                return Err(format!("{LABEL} returned an unknown choice for {id}"));
            }
            let probabilities = answer["probabilities"]
                .as_object()
                .ok_or_else(|| format!("{LABEL} returned invalid probabilities for {id}"))?
                .iter()
                .map(|(label, probability)| {
                    if criteria.get(label).is_none() {
                        return Err(format!(
                            "{LABEL} returned an unknown choice in probabilities for {id}"
                        ));
                    }
                    let probability =
                        unit_interval(probability, &format!("probability for {id}.{label}"))?;
                    Ok((label.clone(), probability))
                })
                .collect::<Result<_, String>>()?;
            Ok(ClassifierAnswer::Choice {
                choice: choice.to_owned(),
                probabilities,
                confidence: confidence()?,
            })
        }
        ClassifierQuestion::Score { levels, .. } if kind == Some("score") => {
            let score = required_number(LABEL, answer.get("score"), &format!("score for {id}"))?;
            if score < 0.0 || score > levels.len().saturating_sub(1) as f64 {
                return Err(format!("{LABEL} returned an out-of-range score for {id}"));
            }
            Ok(ClassifierAnswer::Score {
                score,
                confidence: confidence()?,
            })
        }
        ClassifierQuestion::Bool { .. } if kind == Some("bool") => Ok(ClassifierAnswer::Bool {
            probability: unit_interval(&answer["probability"], &format!("probability for {id}"))?,
        }),
        question => {
            let expected = match question {
                ClassifierQuestion::Choice { .. } => "choice",
                ClassifierQuestion::Score { .. } => "score",
                ClassifierQuestion::Bool { .. } => "bool",
            };
            Err(format!(
                "{LABEL} did not return a {expected} answer for {id}"
            ))
        }
    }
}

fn unit_interval(value: &Value, field: &str) -> Result<f64, String> {
    let number = required_number(LABEL, Some(value), field)?;
    if (0.0..=1.0).contains(&number) {
        Ok(number)
    } else {
        Err(format!("{LABEL} returned an out-of-range {field}"))
    }
}
