//! Client request identity, compatibility hashes and time-ordered UUIDs.
//!
//! [`short_hash`] is a fast deterministic hash used for short display and
//! compat identifiers (session seeds, `fc_` item ids). It is a compatibility
//! algorithm, **not** a cryptographic hash and **not** a durable identity
//! promise: wire/cache-key byte identity and source-qualified crypto hashes
//! (PKCE, AWS signing) keep their exact required encodings in their owning
//! modules and must never be replaced by this utility.
//!
//! [`UuidV7Generator`] owns time-ordered UUIDv7 state.
//! Explicit follower timestamps are preserved exactly, ordinary generation
//! never regresses on clock rollback, and sequence exhaustion fails with a
//! typed error. A generator owns its monotonic state; there is no module
//! global and no generic identity framework.

/// The version of this SDK, from its Cargo manifest.
pub const SDK_VERSION: &str = env!("CARGO_PKG_VERSION");

/// User-Agent format for an explicitly configured request identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum UserAgentMode {
    /// The Opi SDK name.
    Short,
    /// SDK version, target operating system and architecture.
    #[default]
    Detailed,
    /// A complete value supplied by the caller.
    Custom(String),
}

/// Application attribution for providers that support it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientAttribution {
    pub name: String,
    pub url: String,
    pub categories: Vec<String>,
}

/// Whether a layer inherits, clears or replaces application attribution.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Attribution {
    #[default]
    Inherit,
    Disabled,
    App(ClientAttribution),
}

/// Identity defaults for model requests. Fields in a later layer override
/// the corresponding configured defaults. Auth remains provider-managed.
///
/// ```
/// use opi_ai::identity::{Attribution, ClientIdentity, UserAgentMode};
///
/// let client = ClientIdentity {
///     user_agent: Some(UserAgentMode::Custom("example/1".into())),
///     attribution: Attribution::Disabled,
///     ..ClientIdentity::default()
/// };
/// assert_eq!(client.user_agent(), "example/1");
/// ```
///
/// ```compile_fail
/// use opi_ai::identity::{ClientIdentity, UserAgentMode};
///
/// let _ = ClientIdentity {
///     user_agent: Some(UserAgentMode::Custom(7)),
///     ..ClientIdentity::default()
/// };
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientIdentity {
    /// Inherits the collection's mode. Without one, uses a detailed value.
    pub user_agent: Option<UserAgentMode>,
    pub attribution: Attribution,
    /// Version used in detailed mode. Defaults to [`SDK_VERSION`].
    pub version: Option<String>,
}

impl ClientIdentity {
    /// Overlay a later identity, honoring an explicit attribution clear.
    #[must_use]
    pub fn overlay(self, later: Self) -> Self {
        Self {
            user_agent: later.user_agent.or(self.user_agent),
            attribution: match later.attribution {
                Attribution::Inherit => self.attribution,
                chosen => chosen,
            },
            version: later.version.or(self.version),
        }
    }

    /// Version used by the detailed User-Agent format.
    pub fn version(&self) -> &str {
        self.version.as_deref().unwrap_or(SDK_VERSION)
    }

    /// Format this identity's User-Agent.
    pub fn user_agent(&self) -> String {
        match self.user_agent.as_ref().unwrap_or(&UserAgentMode::Detailed) {
            UserAgentMode::Short => "opi-ai".into(),
            UserAgentMode::Custom(value) => value.clone(),
            UserAgentMode::Detailed => format!(
                "opi-ai/{} ({}; {})",
                self.version(),
                std::env::consts::OS,
                std::env::consts::ARCH,
            ),
        }
    }

    /// Map application attribution to the selected provider or its exact
    /// endpoint hostname. An alias can use the same headers at that endpoint.
    pub fn attribution_headers(&self, provider: &str, base_url: &str) -> Vec<(String, String)> {
        let Attribution::App(app) = &self.attribution else {
            return Vec::new();
        };
        let url = url::Url::parse(base_url).ok();
        let host = url.as_ref().and_then(url::Url::host_str);
        if provider == "openrouter" || host == Some("openrouter.ai") {
            let mut headers = vec![
                ("HTTP-Referer".into(), app.url.clone()),
                ("X-OpenRouter-Title".into(), app.name.clone()),
            ];
            if !app.categories.is_empty() {
                headers.push(("X-OpenRouter-Categories".into(), app.categories.join(",")));
            }
            headers
        } else if provider == "nvidia" || host == Some("integrate.api.nvidia.com") {
            let mut chars = app.name.chars();
            let origin = chars
                .next()
                .map(|initial| initial.to_uppercase().chain(chars).collect())
                .unwrap_or_default();
            vec![("X-BILLING-INVOKE-ORIGIN".into(), origin)]
        } else if matches!(provider, "opencode" | "opencode-go") || host == Some("opencode.ai") {
            vec![("x-opencode-client".into(), app.name.clone())]
        } else {
            Vec::new()
        }
    }

    /// Generate the lowest-priority identity headers for the selected route.
    /// Configured, model and request headers take precedence during dispatch.
    pub fn headers(&self, provider: &str, base_url: &str) -> Vec<(String, String)> {
        let mut headers = vec![("User-Agent".into(), self.user_agent())];
        headers.extend(self.attribution_headers(provider, base_url));
        headers
    }
}

/// Maximum UUIDv7 timestamp (48 bits, milliseconds).
const MAX_UUID_V7_TIMESTAMP: u64 = 0xffff_ffff_ffff;

/// Maximum 41-bit sequence before the generator fails with
/// [`UuidV7Error::SequenceExhausted`].
const MAX_SEQUENCE: u64 = (1 << 41) - 1;

/// Fast deterministic hash to shorten long strings.
///
/// Surrogate pairs contribute two UTF-16 code units. The algorithm uses
/// 32-bit wrapping multiplication and a sequential final mix where the
/// second half consumes the updated `h1`. The output concatenates unsigned
/// base36 `h2` and `h1` without padding.
pub fn short_hash(input: &str) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    fn base36(mut value: u32) -> String {
        if value == 0 {
            return "0".to_owned();
        }
        let mut out = Vec::new();
        while value > 0 {
            out.push(DIGITS[(value % 36) as usize]);
            value /= 36;
        }
        out.reverse();
        String::from_utf8(out).expect("base36 digits are ASCII")
    }

    let mut h1: u32 = 0xdead_beef;
    let mut h2: u32 = 0x41c6_ce57;
    for unit in input.encode_utf16() {
        let unit = u32::from(unit);
        h1 = (h1 ^ unit).wrapping_mul(2_654_435_761);
        h2 = (h2 ^ unit).wrapping_mul(1_597_334_677);
    }
    h1 = (h1 ^ (h1 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h2 ^ (h2 >> 13)).wrapping_mul(3_266_489_909);
    h2 = (h2 ^ (h2 >> 16)).wrapping_mul(2_246_822_507)
        ^ (h1 ^ (h1 >> 13)).wrapping_mul(3_266_489_909);
    format!("{}{}", base36(h2), base36(h1))
}

/// Typed UUIDv7 generation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum UuidV7Error {
    /// The requested timestamp is not an integer in `0..=2^48-1`.
    #[error("UUIDv7 timestamp must be an integer between 0 and {MAX_UUID_V7_TIMESTAMP}")]
    InvalidTimestamp,
    /// The generator's 41-bit sequence is exhausted; reuse requires a new
    /// generator.
    #[error("UUIDv7 generator sequence exhausted")]
    SequenceExhausted,
}

/// Time-ordered UUIDv7 generator owning its monotonic timestamp and sequence
/// state.
///
/// `generate` takes the caller-supplied current time (injected for fake-clock
/// determinism) and never regresses on clock rollback; `generate_at` preserves
/// an explicit follower timestamp exactly and does not advance the ordinary
/// rollback floor. The first call seeds a 41-bit sequence from random bytes;
/// later calls increment it until exhaustion, past which generation
/// fails with [`UuidV7Error::SequenceExhausted`].
#[derive(Debug)]
pub struct UuidV7Generator {
    last_ordinary_timestamp: i64,
    sequence: Option<u64>,
}

impl UuidV7Generator {
    /// Create a generator with no state (sequence seeded on first use).
    pub fn new() -> Self {
        Self {
            last_ordinary_timestamp: -1,
            sequence: None,
        }
    }

    /// Generate an ordinary UUIDv7 using the caller-supplied current time in
    /// milliseconds.
    ///
    /// The effective timestamp is `max(now_ms, last_ordinary_timestamp)`, so
    /// a clock rollback never regresses generated ids. Fails with
    /// [`UuidV7Error::InvalidTimestamp`] when `now_ms` exceeds the 48-bit
    /// UUIDv7 timestamp range.
    pub fn generate(&mut self, now_ms: u64) -> Result<String, UuidV7Error> {
        if now_ms > MAX_UUID_V7_TIMESTAMP {
            return Err(UuidV7Error::InvalidTimestamp);
        }
        let effective = (self
            .last_ordinary_timestamp
            .max(i64::try_from(now_ms).expect("u64 fits i64 after the range check")))
            as u64;
        self.last_ordinary_timestamp = effective as i64;
        self.render(effective)
    }

    /// Generate a UUIDv7 with an explicit follower timestamp, preserved
    /// exactly.
    ///
    /// Unlike [`UuidV7Generator::generate`], this path does not advance the
    /// ordinary rollback floor. Fails with
    /// [`UuidV7Error::InvalidTimestamp`] outside `0..=2^48-1`.
    pub fn generate_at(&mut self, timestamp_ms: u64) -> Result<String, UuidV7Error> {
        if timestamp_ms > MAX_UUID_V7_TIMESTAMP {
            return Err(UuidV7Error::InvalidTimestamp);
        }
        self.render(timestamp_ms)
    }

    fn render(&mut self, timestamp: u64) -> Result<String, UuidV7Error> {
        let mut bytes = rand::random::<[u8; 16]>();
        match self.sequence {
            None => {
                self.sequence = Some(
                    (u64::from(bytes[1]) << 32)
                        | (u64::from(bytes[2]) << 24)
                        | (u64::from(bytes[3]) << 16)
                        | (u64::from(bytes[4]) << 8)
                        | u64::from(bytes[5]),
                );
            }
            Some(MAX_SEQUENCE) => return Err(UuidV7Error::SequenceExhausted),
            Some(sequence) => self.sequence = Some(sequence + 1),
        }
        let sequence = self.sequence.expect("sequence just seeded or incremented");

        for index in 0..=5u32 {
            bytes[index as usize] = ((timestamp >> ((5 - index) * 8)) & 0xff) as u8;
        }
        bytes[6] = 0x70 | ((sequence >> 37) & 0x0f) as u8;
        bytes[7] = ((sequence >> 29) & 0xff) as u8;
        bytes[8] = 0x80 | ((sequence >> 23) & 0x3f) as u8;
        bytes[9] = ((sequence >> 15) & 0xff) as u8;
        bytes[10] = ((sequence >> 7) & 0xff) as u8;
        bytes[11] = (((sequence & 0x7f) as u8) << 1) | (bytes[11] & 0x01);

        let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        Ok(format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        ))
    }
}

impl Default for UuidV7Generator {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_SEQUENCE, UuidV7Error, UuidV7Generator};

    #[test]
    fn uuidv7_sequence_exhaustion_is_a_typed_failure() {
        let mut generator = UuidV7Generator::new();
        generator.sequence = Some(MAX_SEQUENCE);
        assert_eq!(
            generator.generate(5_000).unwrap_err(),
            UuidV7Error::SequenceExhausted
        );
        assert_eq!(
            generator.generate_at(6_000).unwrap_err(),
            UuidV7Error::SequenceExhausted
        );
    }
}
