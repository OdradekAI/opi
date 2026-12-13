//! Shared classifier JSON acquisition, header observation and retry policy.

use std::future::Future;
use std::time::Duration;

use secrecy::ExposeSecret;
use serde_json::Value;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use crate::auth::{AuthScheme, ResolvedAuth};
use crate::callbacks::RequestCallbacks;
use crate::classifier::{
    ClassifierCall, ClassifierModelRecord, ClassifierResult, ClassifierStopReason,
};
use crate::http::HttpClient;
use crate::provider::{ProviderError, ProviderErrorSummary};

/// Source default server-delay cap for retries (pi
/// `DEFAULT_MAX_RETRY_DELAY_MS`); `0` disables the cap.
const MAX_RETRY_DELAY_MS: u64 = 60_000;

/// One terminal failure of the attempt loop with its retry classification.
pub(super) struct AttemptFailure {
    pub status: Option<u16>,
    pub x_should_retry: Option<bool>,
    pub server_retry_delay_ms: Option<f64>,
    pub error: ProviderError,
    pub message: String,
}

impl AttemptFailure {
    pub fn is_retryable(&self) -> bool {
        if let Some(should_retry) = self.x_should_retry {
            return should_retry;
        }
        match self.status {
            // No-status network/timeout failures are acquisition failures;
            // successful HTTP bodies with invalid JSON are terminal instead.
            None => matches!(
                self.error,
                ProviderError::Network(_) | ProviderError::Timeout
            ),
            Some(status) => status == 408 || status == 409 || status == 429 || status >= 500,
        }
    }
}

fn cap_ms(max_retry_delay_ms: Option<u64>) -> u64 {
    max_retry_delay_ms.unwrap_or(MAX_RETRY_DELAY_MS)
}

/// Preserve the service label and HTTP status without exposing upstream bodies.
fn format_http_error(label: &str, status: reqwest::StatusCode) -> String {
    format!(
        "{label} {}",
        ProviderErrorSummary::from_http_response(status.as_u16())
    )
}

fn map_status_error(
    label: &str,
    status: reqwest::StatusCode,
    headers: &reqwest::header::HeaderMap,
) -> ProviderError {
    let code = status.as_u16();
    let summary = ProviderErrorSummary::sanitized(format_http_error(label, status));
    match code {
        429 => ProviderError::RateLimited {
            retry_after_ms: crate::retry::parse_retry_after(headers),
        },
        408 | 504 => ProviderError::Timeout,
        401 | 403 => ProviderError::AuthFailed(summary),
        _ => ProviderError::ServiceFault {
            status: code,
            error_name: None,
            retry_after_ms: None,
            detail: summary,
        },
    }
}

/// Server-requested retry delay in milliseconds, or `Err(delay)` when the
/// request exceeds the configured cap (pi `validateServerRetryDelayMs`).
fn server_retry_delay_ms(headers: &reqwest::header::HeaderMap) -> Option<f64> {
    if let Some(value) = headers.get("retry-after-ms").and_then(|v| v.to_str().ok())
        && let Ok(parsed) = value.trim().parse::<f64>()
        && parsed.is_finite()
    {
        return Some(parsed);
    }
    if let Some(value) = headers.get("retry-after").and_then(|v| v.to_str().ok()) {
        let trimmed = value.trim();
        if let Ok(seconds) = trimmed.parse::<f64>()
            && seconds.is_finite()
        {
            return Some(seconds * 1000.0);
        }
        if let Some(delay) = crate::retry::parse_http_date_delay(trimmed) {
            return Some(delay as f64);
        }
    }
    None
}

fn retry_delay_ms(
    failure: &AttemptFailure,
    attempt_index: u32,
    max_retry_delay_ms: Option<u64>,
) -> Result<u64, u64> {
    if let Some(delay) = failure.server_retry_delay_ms {
        let cap = cap_ms(max_retry_delay_ms);
        if cap > 0 && delay > cap as f64 {
            return Err(delay as u64);
        }
        return Ok(delay.max(0.0) as u64);
    }
    // Exponential backoff with jitter in [0.75, 1.0): the source policy.
    let base = (0.5_f64 * 2_f64.powi(attempt_index as i32)).min(8.0) * 1000.0;
    let jitter = 0.75 + (jitter_nanos() % 25) as f64 / 100.0;
    Ok((base * jitter) as u64)
}

fn jitter_nanos() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.subsec_nanos() as u64)
        .unwrap_or(0)
}

/// A required finite number (pi `requiredNumber`).
pub(super) fn required_number(
    label: &str,
    value: Option<&serde_json::Value>,
    field: &str,
) -> Result<f64, String> {
    value
        .and_then(|value| value.as_f64())
        .filter(|number| number.is_finite())
        .ok_or_else(|| format!("{label} returned an invalid {field}"))
}

impl AttemptFailure {
    pub(super) fn local(error: ProviderError) -> Self {
        Self {
            status: None,
            x_should_retry: None,
            server_retry_delay_ms: None,
            message: error.to_string(),
            error,
        }
    }

    fn with_message(error: ProviderError, message: String) -> Self {
        Self {
            message,
            ..Self::local(error)
        }
    }

    pub(super) fn into_result(
        self,
        record: &ClassifierModelRecord,
        call: &ClassifierCall,
    ) -> ClassifierResult {
        if call.cancel.is_cancelled() {
            return ClassifierResult::failure(
                record,
                ClassifierStopReason::Aborted,
                ProviderError::Cancelled,
                "Request aborted".to_owned(),
            );
        }
        ClassifierResult::failure(
            record,
            ClassifierStopReason::Error,
            self.error,
            self.message,
        )
    }
}

/// Validate the guards shared by the two Decisions adapters before payload processing.
pub(super) fn check_decision_auth(
    label: &str,
    api_id: &str,
    record: &ClassifierModelRecord,
    auth: &ResolvedAuth,
    call: &ClassifierCall,
) -> Result<(), AttemptFailure> {
    let config = |message: String| {
        let error = ProviderError::Config(ProviderErrorSummary::sanitized(&message));
        AttemptFailure::with_message(error, message)
    };
    if record.api.as_str() != api_id {
        return Err(config(format!(
            "Unsupported classifier API: {}",
            record.api.as_str()
        )));
    }
    if auth.scheme != AuthScheme::Bearer {
        return Err(config(format!("{label} requires Bearer auth scheme")));
    }
    if auth.secret.expose_secret().is_empty() {
        return Err(AttemptFailure::with_message(
            ProviderError::CredentialNeeded {
                provider_id: record.provider_id.clone(),
            },
            format!("No API key for provider: {}", record.provider_id),
        ));
    }
    if call.callbacks.has_on_raw() || call.callbacks.has_header_transform() {
        let message = format!("{label} supports payload and response observers only");
        return Err(AttemptFailure::with_message(
            ProviderError::UnsupportedCapability(ProviderErrorSummary::sanitized(&message)),
            message,
        ));
    }
    Ok(())
}

pub(super) struct ClassifierHttpPolicy {
    pub label: &'static str,
    pub max_retries: u32,
    pub max_retry_delay_ms: Option<u64>,
    pub retry_network_errors: bool,
    pub gateway_timeout_explanation: Option<&'static str>,
}

pub(super) async fn post_decision(
    http: &HttpClient,
    record: &ClassifierModelRecord,
    url: &str,
    auth: &ResolvedAuth,
    call: &ClassifierCall,
    body: Value,
    policy: ClassifierHttpPolicy,
) -> Result<Value, AttemptFailure> {
    let callbacks = call.callbacks.for_call();
    // Freeze the transformed payload once for all attempts.
    let body = callbacks
        .apply_payload_async(crate::callbacks::ORDINARY_PAYLOAD_VARIANT, body)
        .await
        .map_err(AttemptFailure::local)?;
    let headers = super::shared::headers::ProviderHeaders::default()
        .merge_model_request(&record.headers, &[], &call.extra_headers)
        .map_err(AttemptFailure::local)?;
    let run = post_classifier_json(
        || {
            let request = http
                .client()
                .post(url)
                .bearer_auth(auth.secret.expose_secret())
                .json(&body);
            headers.iter().fold(request, |builder, (name, value)| {
                builder.header(name, value)
            })
        },
        &call.cancel,
        call.timeout,
        Some(&callbacks),
        policy,
    );
    match &call.telemetry_context {
        Some(context) => context.instrument(run).await,
        None => run.await,
    }
}

/// Execute a frozen JSON request. An observed endpoint reports every received
/// head before reading the body or deciding whether to retry.
pub(super) async fn post_classifier_json(
    request: impl Fn() -> reqwest::RequestBuilder,
    cancel: &CancellationToken,
    timeout: Option<Duration>,
    callbacks: Option<&RequestCallbacks>,
    policy: ClassifierHttpPolicy,
) -> Result<Value, AttemptFailure> {
    for attempt_index in 0..=policy.max_retries {
        let attempt = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AttemptFailure::local(ProviderError::Cancelled)),
            result = send_classifier_attempt(request(), cancel, timeout, callbacks, &policy) => result,
        };
        let failure = match attempt {
            Ok(parsed) => return Ok(parsed),
            Err(failure) => failure,
        };
        if attempt_index == policy.max_retries
            || failure.status == Some(504) && policy.gateway_timeout_explanation.is_some()
            || failure.status.is_none()
                && !policy.retry_network_errors
                && matches!(failure.error, ProviderError::Network(_))
            || !failure.is_retryable()
        {
            return Err(failure);
        }
        let delay_ms = match retry_delay_ms(&failure, attempt_index, policy.max_retry_delay_ms) {
            Ok(delay) => delay,
            Err(capped) => {
                let message = format!(
                    "Server requested {}s retry delay (max: {}s). {}",
                    capped.div_ceil(1000),
                    cap_ms(policy.max_retry_delay_ms).div_ceil(1000),
                    failure.message
                );
                return Err(AttemptFailure::with_message(failure.error, message));
            }
        };
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(AttemptFailure::local(ProviderError::Cancelled)),
            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
        }
    }
    unreachable!("the inclusive attempt loop always returns");
}

async fn send_classifier_attempt(
    request: reqwest::RequestBuilder,
    cancel: &CancellationToken,
    timeout: Option<Duration>,
    callbacks: Option<&RequestCallbacks>,
    policy: &ClassifierHttpPolicy,
) -> Result<Value, AttemptFailure> {
    let deadline = timeout.and_then(|timeout| Instant::now().checked_add(timeout));
    let timed_out = || {
        AttemptFailure::with_message(
            ProviderError::Timeout,
            format!(
                "Request timed out after {}ms",
                timeout.unwrap_or_default().as_millis()
            ),
        )
    };
    let response = within_attempt(deadline, request.send())
        .await
        .ok_or_else(timed_out)?
        .map_err(|error| {
            if error.is_timeout() {
                AttemptFailure::with_message(ProviderError::Timeout, "request timed out".into())
            } else {
                network_failure(&error)
            }
        })?;
    let status = response.status();
    if let Some(callbacks) = callbacks {
        let observation = crate::http::notify_response(callbacks, status, response.headers()).await;
        if cancel.is_cancelled() {
            return Err(AttemptFailure::local(ProviderError::Cancelled));
        }
        // A functional callback failure vetoes any attempt retry.
        observation.map_err(AttemptFailure::local)?;
        // A callback that started before the deadline can settle before timeout.
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(timed_out());
        }
    }

    if !status.is_success() {
        let headers = response.headers().clone();
        // A bounded read distinguishes an interrupted body from a complete
        // HTTP error. Public diagnostics retain the HTTP status only.
        let body = within_attempt(
            deadline,
            crate::http::read_bounded_error_body(response, cancel, timeout),
        )
        .await
        .ok_or_else(timed_out)?;
        if !policy.retry_network_errors {
            // Pi's fetch reports an interrupted error body as a body read
            // failure before it can construct a retryable HTTP error.
            body.map_err(AttemptFailure::local)?;
        }
        let code = status.as_u16();
        let message = policy
            .gateway_timeout_explanation
            .filter(|_| code == 504)
            .map_or_else(|| format_http_error(policy.label, status), str::to_owned);
        let x_should_retry = match headers
            .get("x-should-retry")
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
        {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        };
        return Err(AttemptFailure {
            status: Some(code),
            x_should_retry,
            server_retry_delay_ms: server_retry_delay_ms(&headers),
            error: map_status_error(policy.label, status, &headers),
            message,
        });
    }
    let body = within_attempt(deadline, response.text())
        .await
        .ok_or_else(timed_out)?
        .map_err(|error| network_failure(&error))?;
    serde_json::from_str(&body).map_err(|error| {
        let message = format!("{} returned an unexpected response: {error}", policy.label);
        AttemptFailure::with_message(
            ProviderError::StreamError(ProviderErrorSummary::sanitized(&message)),
            message,
        )
    })
}

fn network_failure(error: &reqwest::Error) -> AttemptFailure {
    let message = ProviderErrorSummary::sanitized(error.to_string())
        .as_str()
        .to_owned();
    AttemptFailure::with_message(
        ProviderError::Network(ProviderErrorSummary::sanitized(&message)),
        message,
    )
}

async fn within_attempt<T>(
    deadline: Option<Instant>,
    operation: impl Future<Output = T>,
) -> Option<T> {
    match deadline {
        Some(deadline) => tokio::time::timeout_at(deadline, operation).await.ok(),
        None => Some(operation.await),
    }
}
