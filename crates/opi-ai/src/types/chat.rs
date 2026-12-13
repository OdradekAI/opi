//! Complete immutable chat-route records.

use super::identity::ApiId;
use super::model::{ModelInfo, WireApi};

/// The complete chat record one ordinary call binds to: provider id, bare
/// model id, and the full [`ModelInfo`] (wire, optional exact API identity,
/// capabilities, compat).
///
/// A record does not need catalog membership: calls dispatch on the record's
/// provider and API/wire exactly as the caller supplied them. Same-ID catalog data
/// never replaces a frozen record.
#[derive(Debug, Clone)]
pub struct ChatModelRecord {
    provider_id: String,
    info: ModelInfo,
}

impl ChatModelRecord {
    /// Build one complete record.
    pub fn new(provider_id: impl Into<String>, info: ModelInfo) -> Self {
        Self {
            provider_id: provider_id.into(),
            info,
        }
    }

    /// Owning provider id of the record.
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }

    /// Bare model id (no provider prefix).
    pub fn model_id(&self) -> &str {
        &self.info.id
    }

    /// Exact wire API of the record.
    pub fn wire_api(&self) -> crate::types::model::WireApi {
        self.info.wire_api
    }

    /// The full model metadata.
    pub fn info(&self) -> &ModelInfo {
        &self.info
    }

    pub(crate) fn spec(&self) -> String {
        format!("{}:{}", self.provider_id, self.info.id)
    }
}

/// The identity available for a terminal before a provider reports its route.
#[derive(Clone)]
pub(crate) struct RequestedRoute {
    pub(crate) provider: String,
    pub(crate) model: String,
    pub(crate) wire: Option<WireApi>,
    pub(crate) api_id: Option<ApiId>,
}

impl From<&ChatModelRecord> for RequestedRoute {
    fn from(record: &ChatModelRecord) -> Self {
        Self {
            provider: record.provider_id().into(),
            model: record.model_id().into(),
            wire: Some(record.wire_api()),
            api_id: record.info().api_id().cloned(),
        }
    }
}
