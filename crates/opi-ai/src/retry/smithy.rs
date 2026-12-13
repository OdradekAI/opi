//! AWS Smithy V2 retry modes for Bedrock generation sends (task 20.20).
//!
//! The retry algorithm follows `dist-cjs/submodules/retry/index.js` from
//! `@smithy/core` 3.33.3 and 3.41.1 with the Bedrock error model from
//! `@aws-sdk/client-bedrock-runtime@3.1127.0` (`x-amzn-errortype` names and
//! the modeled `$retryable` traits). The crate's
//! single acquisition owner (the private core behind the public
//! [`crate::retry::AcquisitionPolicy`]) applies it
//! through
//! [`crate::retry::RetrySourcePolicy::Smithy`]
//! when a [`crate::retry::smithy::SmithyRetryConfig`] is frozen into the per-call policy.
//!
//! * Explicit configuration supports `standard` and `adaptive` and returns
//!   a typed error for an unknown name. The built-in Bedrock client follows
//!   the SDK's raw `adaptive` opt-in when loading host configuration.
//! * Smithy 3.33.3 selects the 2026 constants from `SMITHY_NEW_RETRIES_2026`
//!   at module load. Smithy 3.41.1 always uses them. The built-in Bedrock
//!   client follows 3.41.1. Explicit configuration can select either flavor.
//! * The retry quota starts at 500 tokens per logical call and is never
//!   shared across calls or instances; auth-source exchanges never draw from
//!   it (source exchanges and generation sends are counted separately by the
//!   source transports and the acquisition owner).
//! * Server hints (`Retry-After`/`x-amz-retry-after`) are bounded by the
//!   Smithy rule `max(delay, min(hint, delay + 5s))`; the helper family's
//!   60-second advisory bound is never applied to Smithy modes.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use crate::provider::ProviderError;

/// Maximum backoff delay (fixed by the source).
pub const SMITHY_MAX_RETRY_DELAY_MS: u64 = 20_000;
/// Initial retry-quota capacity per logical call (fixed by the source).
pub const SMITHY_INITIAL_RETRY_TOKENS: u32 = 500;
/// Hint headroom applied on top of the computed backoff delay.
const SMITHY_HINT_HEADROOM_MS: u64 = 5_000;

/// A known AWS retry mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmithyRetryMode {
    /// The standard quota/backoff mode (default).
    Standard,
    /// Standard plus the client-side adaptive rate limiter.
    Adaptive,
}

impl SmithyRetryMode {
    /// Parse an explicit mode value. Recognizes the two lowercase names
    /// after trimming and returns a typed error for other inputs.
    pub fn parse(value: &str) -> Result<Self, AwsRetryConfigError> {
        match value.trim() {
            "standard" => Ok(Self::Standard),
            "adaptive" => Ok(Self::Adaptive),
            other => Err(AwsRetryConfigError::UnknownMode(other.to_owned())),
        }
    }

    /// The configured mode name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Adaptive => "adaptive",
        }
    }
}

/// A scoped retry configuration failure. Both variants keep the offending
/// value; neither silently falls back to a default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AwsRetryConfigError {
    /// `AWS_RETRY_MODE`/`retry_mode` named no published mode.
    UnknownMode(String),
    /// `AWS_MAX_ATTEMPTS`/`max_attempts` did not parse as a number.
    InvalidMaxAttempts {
        /// Where the unparsable value came from.
        source: MaxAttemptsSource,
        /// The raw configured value.
        value: String,
    },
}

/// Which input supplied a `max_attempts` value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaxAttemptsSource {
    /// The scoped `AWS_MAX_ATTEMPTS` environment value.
    ScopedEnvironment,
    /// The shared-config profile `max_attempts` entry.
    SharedProfile,
}

impl std::fmt::Display for MaxAttemptsSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ScopedEnvironment => write!(f, "environment variable AWS_MAX_ATTEMPTS"),
            Self::SharedProfile => write!(f, "shared config file entry max_attempts"),
        }
    }
}

impl std::fmt::Display for AwsRetryConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownMode(mode) => write!(f, "unknown AWS retry mode '{mode}'"),
            Self::InvalidMaxAttempts { source, value } => {
                write!(f, "{source} must be a number, got \"{value}\"")
            }
        }
    }
}

impl std::error::Error for AwsRetryConfigError {}

/// The frozen AWS retry configuration for one Bedrock provider bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmithyRetryConfig {
    /// The retry mode.
    pub mode: SmithyRetryMode,
    /// Select the 2026 constants. The explicit configuration defaults to
    /// the legacy flavor. Built-in Bedrock uses the fixed 2026 constants
    /// from Smithy 3.41.1.
    pub smithy_2026: bool,
    /// The total attempt budget (initial send included). The source default
    /// is 3 (two extra sends).
    pub max_attempts: u32,
}

impl Default for SmithyRetryConfig {
    fn default() -> Self {
        Self {
            mode: SmithyRetryMode::Standard,
            smithy_2026: false,
            max_attempts: 3,
        }
    }
}

impl SmithyRetryConfig {
    /// The acquisition policy freezing this configuration for one logical
    /// call. `max_retries` mirrors the total budget as extra sends so the
    /// shared counters stay coherent; admission itself is governed by
    /// `max_attempts`.
    pub fn acquisition_policy(&self) -> crate::retry::AcquisitionPolicy {
        crate::retry::AcquisitionPolicy {
            max_retries: self.max_attempts.saturating_sub(1),
            source: crate::retry::RetrySourcePolicy::Smithy(self.clone()),
            ..crate::retry::AcquisitionPolicy::default()
        }
    }
}

/// Explicit retry settings. Supplied environment values win over the shared
/// profile, which wins over the defaults.
#[derive(Debug, Clone, Copy, Default)]
pub struct ScopedRetryInputs<'a> {
    /// Scoped `AWS_RETRY_MODE`.
    pub env_retry_mode: Option<&'a str>,
    /// Scoped `AWS_MAX_ATTEMPTS` (raw text; parsed with the source's
    /// leading-integer semantics).
    pub env_max_attempts: Option<&'a str>,
    /// Shared-config profile `retry_mode` entry.
    pub profile_retry_mode: Option<&'a str>,
    /// Shared-config profile `max_attempts` entry.
    pub profile_max_attempts: Option<&'a str>,
}

/// Resolve explicit retry settings in precedence order from environment,
/// shared profile and defaults (standard, legacy constants, 3 total
/// attempts). Skips blank values. An unknown mode or unparsable attempt
/// count returns a typed failure.
pub fn resolve_smithy_retry_config(
    inputs: ScopedRetryInputs<'_>,
) -> Result<SmithyRetryConfig, AwsRetryConfigError> {
    let mode_value = non_empty(inputs.env_retry_mode).or(non_empty(inputs.profile_retry_mode));
    let mode = match mode_value {
        Some(value) => SmithyRetryMode::parse(value)?,
        None => SmithyRetryMode::Standard,
    };
    let attempts_value = non_empty(inputs.env_max_attempts)
        .map(|value| (value, MaxAttemptsSource::ScopedEnvironment))
        .or(non_empty(inputs.profile_max_attempts)
            .map(|value| (value, MaxAttemptsSource::SharedProfile)));
    let max_attempts = match attempts_value {
        Some((value, source)) => {
            parse_max_attempts(value).ok_or(AwsRetryConfigError::InvalidMaxAttempts {
                source,
                value: value.to_owned(),
            })?
        }
        None => 3,
    };
    Ok(SmithyRetryConfig {
        mode,
        smithy_2026: false,
        max_attempts,
    })
}

/// Read the decimal or hexadecimal prefix consumed by Smithy's JavaScript
/// `parseInt`. A signed negative budget admits the initial send only. Positive
/// budgets saturate at the representable Rust limit.
pub(crate) fn parse_max_attempts(value: &str) -> Option<u32> {
    let value = value.trim_start_matches(smithy_whitespace);
    let (negative, digits) = match value.strip_prefix('-') {
        Some(digits) => (true, digits),
        None => (false, value.strip_prefix('+').unwrap_or(value)),
    };
    let (digits, radix) = match digits
        .strip_prefix("0x")
        .or_else(|| digits.strip_prefix("0X"))
    {
        Some(digits) => (digits, 16),
        None => (digits, 10),
    };
    let mut digits = digits.chars().map_while(|digit| digit.to_digit(radix));
    let first = digits.next()?;
    let budget = digits.fold(first, |budget, digit| {
        budget.saturating_mul(radix).saturating_add(digit)
    });
    Some(if negative { 0 } else { budget })
}

fn smithy_whitespace(ch: char) -> bool {
    ch == '\u{feff}' || (ch.is_whitespace() && ch != '\u{85}')
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.trim().is_empty())
}

/// Extract the `retry_mode` and `max_attempts` entries of one shared-config
/// profile. When no profile is selected, use `default`.
pub fn read_profile_retry_entries(
    config_text: &str,
    profile: Option<&str>,
) -> (Option<String>, Option<String>) {
    let profile = profile.unwrap_or("default");
    let mut entries = read_retry_entries(config_text, &format!("profile.{profile}"));
    if profile == "default" && !entries.populated {
        entries = read_retry_entries(config_text, profile);
    }
    (
        entries.mode.map(str::to_owned),
        entries.attempts.map(str::to_owned),
    )
}

#[cfg(feature = "builtins")]
pub(crate) fn read_credentials_profile_retry_entries(
    credentials_text: &str,
    profile: &str,
) -> (Option<String>, Option<String>) {
    let entries = read_retry_entries(credentials_text, profile);
    (
        entries.mode.map(str::to_owned),
        entries.attempts.map(str::to_owned),
    )
}

#[derive(Default)]
struct RetryEntries<'a> {
    /// Smithy replaces the unprefixed default section with a populated
    /// profile default section even when that section lacks retry fields.
    populated: bool,
    mode: Option<&'a str>,
    attempts: Option<&'a str>,
}

fn read_retry_entries<'a>(config: &'a str, section: &str) -> RetryEntries<'a> {
    let mut entries = RetryEntries::default();
    let mut in_section = false;
    let mut in_subsection = false;
    for line in config.lines() {
        let comment = line.match_indices(['#', ';']).find(|(index, _)| {
            line[..*index]
                .chars()
                .next_back()
                .is_none_or(smithy_whitespace)
        });
        let trimmed = comment
            .map_or(line, |(index, _)| &line[..index])
            .trim_matches(smithy_whitespace);
        if let Some(header) = trimmed
            .strip_prefix('[')
            .and_then(|header| header.strip_suffix(']'))
        {
            if matches!(header, "__proto__" | "profile __proto__") {
                return RetryEntries::default();
            }
            in_section = match named_profile_header(header) {
                Some(name) => section.strip_prefix("profile.") == Some(name),
                None => header == section,
            };
            in_subsection = false;
            continue;
        }
        if !in_section {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            continue;
        };
        if key.is_empty() {
            continue;
        }
        let value = value.trim_matches(smithy_whitespace);
        if value.is_empty() {
            in_subsection = true;
            continue;
        }
        entries.populated = true;
        if !line.starts_with(smithy_whitespace) {
            in_subsection = false;
        }
        if !in_subsection {
            match key.trim_matches(smithy_whitespace) {
                "retry_mode" => entries.mode = Some(value),
                "max_attempts" => entries.attempts = Some(value),
                _ => {}
            }
        }
    }
    entries
}

fn named_profile_header(header: &str) -> Option<&str> {
    let (kind, name) = header.split_once(smithy_whitespace)?;
    if kind != "profile" {
        return None;
    }
    let name = name
        .strip_prefix('"')
        .and_then(|name| name.strip_suffix('"'))
        .or_else(|| {
            name.strip_prefix('\'')
                .and_then(|name| name.strip_suffix('\''))
        })
        .unwrap_or(name);
    (!name.is_empty()
        && name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || b"_-@+.%:/".contains(&ch)))
    .then_some(name)
}

/// Classify one observed attempt failure for a Smithy source. Structured
/// service faults classify exactly; the neutral transport taxonomy maps to
/// the source's transient families; everything else is client-terminal.
pub fn classify_attempt_failure(cause: &ProviderError) -> SmithyErrorClass {
    match cause {
        ProviderError::ServiceFault {
            status, error_name, ..
        } => classify_service_failure(*status, error_name.as_deref()),
        ProviderError::RateLimited { .. } => SmithyErrorClass::Throttling,
        ProviderError::Timeout => SmithyErrorClass::Transient,
        ProviderError::Network(_) => SmithyErrorClass::Transient,
        _ => SmithyErrorClass::ClientError,
    }
}

/// The token cost one retry of the given class consumes.
///
/// Legacy constants charge TRANSIENT 10 and THROTTLING 5 (the modified cost
/// type is TRANSIENT); the 2026 constants charge THROTTLING 5 and every
/// other retryable class 14.
pub fn smithy_capacity_cost(class: SmithyErrorClass, smithy_2026: bool) -> u32 {
    match (class, smithy_2026) {
        (SmithyErrorClass::Throttling, true) => 5,
        (_, true) => 14,
        (SmithyErrorClass::Transient, false) => 10,
        (_, false) => 5,
    }
}

/// The exponential base for the given class and flavor: 500ms for throttling
/// (1000ms in 2026), 100ms otherwise (50ms in 2026).
fn smithy_delay_base(class: SmithyErrorClass, smithy_2026: bool) -> u64 {
    match (class, smithy_2026) {
        (SmithyErrorClass::Throttling, true) => 1_000,
        (SmithyErrorClass::Throttling, false) => 500,
        (_, true) => 50,
        (_, false) => 100,
    }
}

/// Compute the Smithy V2 backoff delay for one admitted retry.
///
/// `completed_retries` is the zero-based count of retries already performed.
/// The delay is `floor(u * min(base * 2^completed, 20s))` with full jitter
/// `u in [0, 1)`. A server hint adjusts it with the bounded rule
/// `max(delay, min(hint, delay + 5s))` — the helper family's 60-second
/// advisory bound is never applied here.
pub fn smithy_backoff_delay_ms(
    completed_retries: u32,
    class: SmithyErrorClass,
    smithy_2026: bool,
    hint_ms: Option<u64>,
    unit_jitter: f64,
) -> u64 {
    let base = smithy_delay_base(class, smithy_2026);
    let raw = base.saturating_mul(1u64.checked_shl(completed_retries).unwrap_or(u64::MAX));
    let capped = raw.min(SMITHY_MAX_RETRY_DELAY_MS);
    let delay = (unit_jitter.clamp(0.0, 1.0) * capped as f64).floor() as u64;
    match hint_ms {
        Some(hint) => delay.max(hint.min(delay + SMITHY_HINT_HEADROOM_MS)),
        None => delay,
    }
}

/// Parse the Smithy retry-after hint from one response's headers, in
/// milliseconds.
///
/// The first supported field in response iteration order decides the hint.
/// An invalid first field leaves only the jittered delay. `retry-after`
/// accepts seconds, an IMF-fixdate or a trailing ` GMT, <seconds>` value.
/// Like Node's HTTP handlers, use the first `retry-after` value. Repeated
/// `x-amz-retry-after` values are equivalent to one comma-joined value, which
/// Smithy cannot use as a millisecond delay.
pub fn parse_smithy_retry_after(headers: &http::header::HeaderMap, now_unix: u64) -> Option<u64> {
    let (name, value) = headers
        .iter()
        .find(|(name, _)| matches!(name.as_str(), "retry-after" | "x-amz-retry-after"))?;
    let value = value.to_str().ok()?;
    if name == "retry-after" {
        parse_retry_after_value(value, now_unix)
    } else if headers.get_all(name).iter().nth(1).is_some() {
        None
    } else {
        value.trim().parse().ok()
    }
}

fn parse_retry_after_value(value: &str, now_unix: u64) -> Option<u64> {
    let value = value.trim();
    if value.is_empty() {
        return None;
    }
    // The source's trailing " GMT, <seconds>" form is checked only when the
    // value does not end with "GMT" itself.
    if !value.ends_with("GMT") {
        if let Some((_, seconds)) = value.rsplit_once(" GMT, ")
            && seconds.chars().all(|ch| ch.is_ascii_digit() || ch == '.')
            && !seconds.is_empty()
        {
            let seconds: f64 = seconds.parse().ok()?;
            return Some((seconds * 1000.0) as u64);
        }
        if let Ok(seconds) = value.parse::<f64>() {
            return Some((seconds * 1000.0) as u64);
        }
        return None;
    }
    let date = crate::retry::parse_imf_fixdate(value)?;
    date.checked_sub(now_unix).map(|delta| delta * 1000)
}

/// The per-logical-call retry quota (fixed 500-token lifetime).
#[derive(Debug, Clone)]
pub struct SmithyRetryQuota {
    capacity: u32,
}

impl Default for SmithyRetryQuota {
    fn default() -> Self {
        Self {
            capacity: SMITHY_INITIAL_RETRY_TOKENS,
        }
    }
}

impl SmithyRetryQuota {
    /// The remaining capacity.
    pub fn capacity(&self) -> u32 {
        self.capacity
    }

    /// Whether one retry of the given cost fits in the remaining capacity.
    pub fn has_capacity(&self, cost: u32) -> bool {
        self.capacity >= cost
    }

    /// Consume one retry's cost. Callers check
    /// [`has_capacity`](Self::has_capacity) first.
    pub fn acquire(&mut self, cost: u32) {
        self.capacity = self.capacity.saturating_sub(cost);
    }

    /// Refund after a successful outcome: the last spent cost, or the
    /// no-retry increment (1) when nothing was spent this call. Capped at
    /// the initial capacity.
    pub fn refund(&mut self, spent: Option<u32>) {
        let increment = spent.unwrap_or(1);
        self.capacity = self
            .capacity
            .saturating_add(increment)
            .min(SMITHY_INITIAL_RETRY_TOKENS);
    }
}

/// Time source for the adaptive rate limiter, in Unix seconds.
///
/// `Wall` reads the system clock. `Manual` pops scripted ticks (an empty
/// queue repeats the last tick) so deterministic tests can drive the
/// measured-rate buckets and cubic recovery exactly.
#[derive(Debug, Clone, Default)]
pub enum SmithyClock {
    /// The system clock (production default).
    #[default]
    Wall,
    /// A scripted clock for deterministic tests (nanosecond ticks).
    Manual(Arc<Mutex<VecDeque<u64>>>),
}

impl PartialEq for SmithyClock {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Wall, Self::Wall) => true,
            (Self::Manual(a), Self::Manual(b)) => {
                // Compare the scripted contents, not the Arc identity.
                let a = a.lock().expect("smithy clock poisoned");
                let b = b.lock().expect("smithy clock poisoned");
                *a == *b
            }
            _ => false,
        }
    }
}

impl Eq for SmithyClock {}

impl SmithyClock {
    /// Build a manual clock from scripted ticks given in seconds.
    pub fn manual(ticks_secs: impl IntoIterator<Item = f64>) -> Self {
        let ticks = ticks_secs
            .into_iter()
            .map(|secs| (secs * 1e9) as u64)
            .collect();
        Self::Manual(Arc::new(Mutex::new(ticks)))
    }

    fn now_secs(&self) -> f64 {
        match self {
            Self::Wall => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or_default(),
            Self::Manual(ticks) => {
                let mut queue = ticks.lock().expect("smithy clock poisoned");
                if queue.len() > 1 {
                    queue.pop_front();
                }
                // An empty script repeats the final tick.
                let nanos = queue.front().copied().unwrap_or(0);
                nanos as f64 / 1e9
            }
        }
    }
}

/// The source's adaptive client-side rate limiter: an EWMA-measured request
/// rate over half-second buckets, a CUBIC send-rate controller that cuts the
/// rate multiplicatively on throttling and grows it cubically afterwards,
/// and a token bucket that gates sends once enabled.
///
/// The limiter is disabled until the first throttling outcome; before that,
/// send tokens are free. All math mirrors the pinned source (beta 0.7,
/// scale constant 0.4, smoothing 0.8, minimum capacity 1, minimum fill rate
/// 0.5, eight-decimal precision).
#[derive(Debug, Clone)]
pub struct AdaptiveRateLimiter {
    clock: SmithyClock,
    beta: f64,
    min_capacity: f64,
    min_fill_rate: f64,
    scale_constant: f64,
    smooth: f64,
    enabled: bool,
    available_tokens: f64,
    last_max_rate: f64,
    measured_tx_rate: f64,
    request_count: f64,
    fill_rate: f64,
    last_throttle_time: f64,
    last_timestamp: f64,
    last_tx_rate_bucket: f64,
    max_capacity: f64,
    time_window: f64,
}

impl AdaptiveRateLimiter {
    /// Construct the limiter with the source's default parameters.
    pub fn new(clock: SmithyClock) -> Self {
        let now = clock.now_secs();
        let bucket_now = clock.now_secs();
        Self {
            clock,
            beta: 0.7,
            min_capacity: 1.0,
            min_fill_rate: 0.5,
            scale_constant: 0.4,
            smooth: 0.8,
            enabled: false,
            available_tokens: 0.0,
            last_max_rate: 0.0,
            measured_tx_rate: 0.0,
            request_count: 0.0,
            fill_rate: 0.5,
            last_throttle_time: now,
            last_timestamp: 0.0,
            last_tx_rate_bucket: bucket_now.floor(),
            max_capacity: 1.0,
            time_window: 0.0,
        }
    }

    /// Whether the token bucket is enabled (after the first throttle).
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// The current fill rate (sends per second).
    pub fn fill_rate(&self) -> f64 {
        self.fill_rate
    }

    /// The currently available send tokens.
    pub fn available_tokens(&self) -> f64 {
        self.available_tokens
    }

    /// The EWMA-measured transmit rate.
    pub fn measured_tx_rate(&self) -> f64 {
        self.measured_tx_rate
    }

    /// The limiter clock's current seconds.
    pub fn wall_secs(&self) -> f64 {
        self.clock.now_secs()
    }

    /// Reserve one send token at `at_secs` and return the estimated wait.
    /// A disabled bucket returns zero and consumes nothing.
    pub fn send_token_wait_ms(&mut self, at_secs: f64) -> u64 {
        if !self.enabled {
            return 0;
        }
        self.refill(at_secs);
        let delay = self.token_deficit_delay_ms();
        self.available_tokens -= 1.0;
        delay
    }

    /// Debit a token only when it exists at the sampled time. A caller that
    /// must wait checks again when its timer wakes.
    #[cfg(feature = "provider-bedrock")]
    pub(crate) fn try_acquire_send_token(&mut self) -> std::time::Duration {
        if !self.enabled {
            return std::time::Duration::ZERO;
        }
        self.refill(self.clock.now_secs());
        let delay = self.token_deficit_delay_ms();
        if delay == 0 {
            self.available_tokens -= 1.0;
        }
        std::time::Duration::from_millis(delay)
    }

    fn token_deficit_delay_ms(&self) -> u64 {
        (((1.0 - self.available_tokens) / self.fill_rate) * 1000.0).ceil() as u64
    }

    /// Record one outcome, updating the measured rate and the CUBIC send
    /// rate. A throttling outcome cuts the rate and enables the bucket; a
    /// success outcome grows the rate cubically.
    pub fn update_client_sending_rate(&mut self, throttled: bool) {
        self.update_measured_rate();
        let now = self.clock.now_secs();
        let calculated_rate = if throttled {
            let rate_to_use = if !self.enabled {
                self.measured_tx_rate
            } else {
                self.measured_tx_rate.min(self.fill_rate)
            };
            self.last_max_rate = rate_to_use;
            self.calculate_time_window();
            self.last_throttle_time = now;
            self.enabled = true;
            self.cubic_throttle(rate_to_use)
        } else {
            self.calculate_time_window();
            self.cubic_success(now)
        };
        let new_rate = calculated_rate.min(2.0 * self.measured_tx_rate);
        self.update_token_bucket_rate(new_rate);
    }

    fn refill(&mut self, timestamp: f64) {
        if self.last_timestamp == 0.0 {
            self.last_timestamp = timestamp;
            return;
        }
        let fill_amount = (timestamp - self.last_timestamp) * self.fill_rate;
        self.available_tokens = self.max_capacity.min(self.available_tokens + fill_amount);
        self.last_timestamp = timestamp;
    }

    fn calculate_time_window(&mut self) {
        self.time_window =
            get_precise(((self.last_max_rate * (1.0 - self.beta)) / self.scale_constant).cbrt());
    }

    fn cubic_throttle(&self, rate_to_use: f64) -> f64 {
        get_precise(rate_to_use * self.beta)
    }

    fn cubic_success(&self, timestamp: f64) -> f64 {
        get_precise(
            self.scale_constant * (timestamp - self.last_throttle_time - self.time_window).powi(3)
                + self.last_max_rate,
        )
    }

    fn update_token_bucket_rate(&mut self, new_rate: f64) {
        let now = self.clock.now_secs();
        self.refill(now);
        self.fill_rate = new_rate.max(self.min_fill_rate);
        self.max_capacity = new_rate.max(self.min_capacity);
        self.available_tokens = self.available_tokens.min(self.max_capacity);
    }

    fn update_measured_rate(&mut self) {
        let t = self.clock.now_secs();
        let time_bucket = (t * 2.0).floor() / 2.0;
        self.request_count += 1.0;
        if time_bucket > self.last_tx_rate_bucket {
            let current_rate = self.request_count / (time_bucket - self.last_tx_rate_bucket);
            self.measured_tx_rate = get_precise(
                current_rate * self.smooth + self.measured_tx_rate * (1.0 - self.smooth),
            );
            self.request_count = 0.0;
            self.last_tx_rate_bucket = time_bucket;
        }
    }
}

/// The source rounds controller values to eight decimals.
fn get_precise(value: f64) -> f64 {
    (value * 1e8).round() / 1e8
}

pub use crate::errors::{SmithyErrorClass, classify_service_failure};
