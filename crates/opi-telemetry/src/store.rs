//! Detached query results. Span times are epoch milliseconds and event times
//! are milliseconds relative to the span start.

use crate::{AttributeValue, Attributes, MetricKind, SpanStatus};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredEvent {
    pub name: String,
    pub time_ms: f64,
    pub attributes: Attributes,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredLink {
    pub trace_id: String,
    pub span_id: String,
    #[serde(default)]
    pub attributes: Attributes,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredSpan {
    pub id: String,
    pub trace_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub name: String,
    pub started_ms: f64,
    pub ended_ms: f64,
    pub attributes: Attributes,
    pub events: Vec<StoredEvent>,
    pub links: Vec<StoredLink>,
    pub status: SpanStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredTrace {
    pub trace_id: String,
    pub spans: Vec<StoredSpan>,
}

/// Opaque continuation. Pass the preceding page's cursor with the same filters.
/// Its JSON encoding is the pair of the last trace's start time and ID.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TraceCursor(pub(crate) f64, pub(crate) String);

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TraceQuery {
    /// Name of the earliest settled span.
    pub name: Option<String>,
    /// String, number and boolean equalities must all match the same span.
    pub attributes: Attributes,
    /// Require at least one error in the trace.
    pub errors: bool,
    /// Inclusive bounds on the earliest settled span's start.
    pub start_min: Option<f64>,
    pub start_max: Option<f64>,
    /// Page size, defaulting to 20. Zero returns an empty page without a cursor.
    pub limit: Option<usize>,
    pub cursor: Option<TraceCursor>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TracePage {
    pub traces: Vec<StoredTrace>,
    pub cursor: Option<TraceCursor>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct MetricQuery {
    pub name: String,
    /// Inclusive bounds on the measurement interval's start.
    pub start_min: Option<f64>,
    pub start_max: Option<f64>,
    /// String, number and boolean equalities on the measurement.
    pub attributes: Attributes,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredMetric {
    pub interval_ms: f64,
    pub name: String,
    pub kind: MetricKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    pub attributes: Attributes,
    pub count: u64,
    pub sum: f64,
    pub min: f64,
    pub max: f64,
}

pub(crate) fn in_range(time: f64, min: Option<f64>, max: Option<f64>) -> bool {
    min.is_none_or(|min| time >= min) && max.is_none_or(|max| time <= max)
}

pub(crate) fn attributes_match(recorded: &Attributes, query: &Attributes) -> bool {
    query.iter().all(|(key, value)| {
        matches!(
            value,
            AttributeValue::String(_) | AttributeValue::Number(_) | AttributeValue::Boolean(_)
        ) && recorded.get(key) == Some(value)
    })
}
