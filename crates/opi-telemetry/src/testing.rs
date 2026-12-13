//! Runner-independent conformance cases for telemetry adapters.
//!
//! Each run acquires a fresh fixture. Snapshot readers may flush a buffered
//! adapter. The suite awaits `close` after the body succeeds or returns an
//! error, and closes additional fixtures in reverse acquisition order.
//!
//! ```
//! use opi_telemetry::memory::Recorder;
//! use opi_telemetry::testing::{adapter_conformance, CaseError, CaseOutcome};
//!
//! async fn verify_memory() -> Result<(), CaseError> {
//!     for case in adapter_conformance() {
//!         let outcome = case.run(async || Ok(Recorder::default())).await?;
//!         assert_eq!(outcome, CaseOutcome::Passed, "{}", case.name());
//!     }
//!     Ok(())
//! }
//! ```

mod capabilities;
mod spans;

use std::error::Error;
use std::fmt;
use std::future::{Future, ready};

use crate::memory::{MeasurementSnapshot, Recorder, SpanSnapshot};
use crate::{Result, TelemetryCarrier, TelemetryContext, TelemetryError};

/// An isolated adapter and readers for its normalized snapshots.
///
/// Readers return detached values in recording order (start order for spans).
/// Return `None` from `measurement_reader` or `propagation` to skip the
/// corresponding optional cases.
pub trait AdapterFixture: Sized {
    fn context(&self) -> TelemetryContext;

    fn read_spans(&self) -> impl Future<Output = Result<Vec<SpanSnapshot>>>;

    fn measurement_reader(&self) -> Option<impl AsyncFnOnce() -> Result<Vec<MeasurementSnapshot>>> {
        false.then_some(async || Ok(Vec::new()))
    }

    /// Return an extractor that preserves opaque identities from compatible adapters.
    fn propagation(
        &self,
    ) -> Option<impl Fn(Option<&TelemetryCarrier>) -> Result<TelemetryContext>> {
        None::<fn(Option<&TelemetryCarrier>) -> Result<TelemetryContext>>
    }

    /// Flush or release resources that require asynchronous teardown.
    /// Keep resources owned by the fixture or its closing future so that
    /// cancellation and panics still run ordinary Rust destructors.
    fn close(self) -> impl Future<Output = Result<()>> {
        ready(Ok(()))
    }
}

impl AdapterFixture for Recorder {
    fn context(&self) -> TelemetryContext {
        self.context()
    }

    async fn read_spans(&self) -> Result<Vec<SpanSnapshot>> {
        Ok(self.span_snapshots())
    }

    fn measurement_reader(&self) -> Option<impl AsyncFnOnce() -> Result<Vec<MeasurementSnapshot>>> {
        Some(async || Ok(self.measurement_snapshots()))
    }

    fn propagation(
        &self,
    ) -> Option<impl Fn(Option<&TelemetryCarrier>) -> Result<TelemetryContext>> {
        Some(|carrier: Option<&TelemetryCarrier>| Ok(self.extract(carrier)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseOutcome {
    Passed,
    /// The fixture did not advertise the optional capability under test.
    Skipped,
}

/// An adapter error, a failed assertion or a teardown failure from one run.
#[derive(Debug)]
pub enum CaseError {
    Factory(TelemetryError),
    Operation(TelemetryError),
    Check(String),
    Cleanup(TelemetryError),
    BodyAndCleanup {
        body: Box<CaseError>,
        cleanup: TelemetryError,
    },
}

impl fmt::Display for CaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Factory(error) => write!(f, "fixture factory failed: {error}"),
            Self::Operation(error) => write!(f, "fixture operation failed: {error}"),
            Self::Check(message) => f.write_str(message),
            Self::Cleanup(error) => write!(f, "fixture cleanup failed: {error}"),
            Self::BodyAndCleanup { body, cleanup } => {
                write!(f, "{body}; fixture cleanup also failed: {cleanup}")
            }
        }
    }
}

impl Error for CaseError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Factory(error) | Self::Operation(error) | Self::Cleanup(error) => Some(error),
            Self::BodyAndCleanup { body, .. } => Some(body.as_ref()),
            Self::Check(_) => None,
        }
    }
}

impl From<TelemetryError> for CaseError {
    fn from(error: TelemetryError) -> Self {
        Self::Operation(error)
    }
}

type CaseResult<T = CaseOutcome> = std::result::Result<T, CaseError>;

/// A named adapter check that can run under a caller's chosen executor.
#[derive(Clone, Copy, Debug)]
pub struct AdapterConformanceCase {
    group: &'static str,
    name: &'static str,
    check: Check,
}

impl AdapterConformanceCase {
    pub fn group(&self) -> &'static str {
        self.group
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    /// Run with fresh fixtures. The factory must be able to create multiple
    /// independent instances for the propagation case that crosses adapters.
    /// Like other Rust futures, a run makes progress only when polled.
    pub async fn run<F: AdapterFixture>(
        &self,
        factory: impl AsyncFn() -> Result<F>,
    ) -> std::result::Result<CaseOutcome, CaseError> {
        with_fixture(&factory, async |fixture| match self.check {
            Check::Capabilities => capabilities::contexts(fixture).await,
            Check::Measurements => capabilities::measurements(fixture).await,
            Check::Metadata => capabilities::metadata(fixture).await,
            Check::Links => spans::links(fixture).await,
            Check::SettledLinks => spans::settled_links(fixture).await,
            Check::Carrier => capabilities::carrier(fixture).await,
            Check::Roots => capabilities::fallback_roots(fixture).await,
            Check::Hops => capabilities::hops(fixture, &factory).await,
            Check::Admission => spans::admission(fixture).await,
            Check::Rejection => spans::rejection(fixture).await,
            Check::Status => spans::explicit_status(fixture).await,
            Check::Recording => spans::recording(fixture).await,
            Check::Settled => spans::settled(fixture).await,
            Check::Parentage => spans::parentage(fixture).await,
        })
        .await
    }
}

#[derive(Clone, Copy, Debug)]
enum Check {
    Capabilities,
    Measurements,
    Metadata,
    Links,
    SettledLinks,
    Carrier,
    Roots,
    Hops,
    Admission,
    Rejection,
    Status,
    Recording,
    Settled,
    Parentage,
}

const fn case(group: &'static str, name: &'static str, check: Check) -> AdapterConformanceCase {
    AdapterConformanceCase { group, name, check }
}

/// The adapter cases in registration order. Listing them never creates a fixture.
pub fn adapter_conformance() -> &'static [AdapterConformanceCase] {
    const CASES: &[AdapterConformanceCase] = &[
        case(
            "capabilities",
            "carries adapter capabilities through contexts and spans",
            Check::Capabilities,
        ),
        case(
            "metrics",
            "records ordered measurements and optional histogram exemplars",
            Check::Measurements,
        ),
        case(
            "metrics",
            "copies instrument metadata and measurement attributes",
            Check::Metadata,
        ),
        case(
            "links",
            "records initial and late links without changing parents",
            Check::Links,
        ),
        case(
            "links",
            "ignores links added after source settlement",
            Check::SettledLinks,
        ),
        case(
            "propagation",
            "roundtrips parent identity through JSON without retaining the carrier",
            Check::Carrier,
        ),
        case(
            "propagation",
            "absent and unknown carriers produce recorded roots",
            Check::Roots,
        ),
        case(
            "propagation",
            "propagates across fresh adapters and multiple hops",
            Check::Hops,
        ),
        case(
            "callback lifecycle",
            "admits once synchronously and preserves the result",
            Check::Admission,
        ),
        case(
            "callback lifecycle",
            "preserves synchronous and asynchronous rejection values",
            Check::Rejection,
        ),
        case(
            "status",
            "uses last explicit status without automatic overwrite",
            Check::Status,
        ),
        case(
            "recording",
            "merges attributes and records ordered events",
            Check::Recording,
        ),
        case(
            "recording",
            "makes calls after settlement inert",
            Check::Settled,
        ),
        case(
            "parentage",
            "records nested and concurrent child relationships",
            Check::Parentage,
        ),
    ];
    CASES
}

async fn with_fixture<F, T>(
    factory: &impl AsyncFn() -> Result<F>,
    body: impl AsyncFnOnce(&F) -> CaseResult<T>,
) -> CaseResult<T>
where
    F: AdapterFixture,
{
    let fixture = factory().await.map_err(CaseError::Factory)?;
    let outcome = body(&fixture).await;
    match (outcome, fixture.close().await) {
        (result, Ok(())) => result,
        (Ok(_), Err(error)) => Err(CaseError::Cleanup(error)),
        (Err(body), Err(cleanup)) => Err(CaseError::BodyAndCleanup {
            body: Box::new(body),
            cleanup,
        }),
    }
}

fn check(condition: bool, message: &str) -> CaseResult<()> {
    if condition {
        Ok(())
    } else {
        Err(CaseError::Check(message.into()))
    }
}

fn equal<T: PartialEq + fmt::Debug>(actual: T, expected: T, field: &str) -> CaseResult<()> {
    if actual == expected {
        Ok(())
    } else {
        Err(CaseError::Check(format!(
            "{field}: expected {expected:?}, got {actual:?}"
        )))
    }
}

fn find_span<'a>(spans: &'a [SpanSnapshot], name: &str) -> CaseResult<&'a SpanSnapshot> {
    spans
        .iter()
        .find(|span| span.record.name == name)
        .ok_or_else(|| CaseError::Check(format!("expected recorded span {name}")))
}
