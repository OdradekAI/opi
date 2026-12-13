//! Public construction and defaulting for the [`Models`](crate::models::Models) facade.

use super::*;

impl Models {
    /// Construct an empty driver with an independent memory credential store.
    /// Registers no provider, needs no runtime, and performs no external source
    /// discovery or environment/file/network I/O.
    pub fn new() -> Self {
        Self {
            registry: RegistryOwner::new(ProviderRegistry::new()),
            auth_owner: AuthOwner::new(),
            compat: HashMap::new(),
            catalog_owner: CatalogOwner::new(),
            operation_owner: OperationOwner::new(),
            chat_identity: None,
        }
    }

    /// Wrap an existing registry to layer the driver semantics onto providers
    /// constructed by an outer factory. Owns an independent memory credential
    /// store without discovering external credential sources.
    ///
    /// Pre-registered providers are lookup-only until replaced by
    /// [`register_route`](Self::register_route) or
    /// [`register_chat_api`](Self::register_chat_api):
    /// [`Models::check_auth`] returns `Ok(None)` and
    /// [`prepare_call`](Self::prepare_call) returns
    /// [`ModelsError::RouteNotDispatchable`].
    pub fn from_registry(registry: ProviderRegistry) -> Self {
        Self {
            registry: RegistryOwner::new(registry),
            auth_owner: AuthOwner::new(),
            compat: HashMap::new(),
            catalog_owner: CatalogOwner::new(),
            operation_owner: OperationOwner::new(),
            chat_identity: None,
        }
    }
    /// Set identity defaults for future chat calls on adapters supported by
    /// [the per-call option](Request::with_client_identity). Existing calls
    /// retain their captured identity. Pass `None` to clear the default.
    pub fn set_chat_identity(&mut self, identity: Option<crate::identity::ClientIdentity>) {
        self.chat_identity = identity.map(Arc::new);
    }

    pub(super) fn apply_chat_identity(&self, request: &mut Request) {
        if let Some(defaults) = &self.chat_identity {
            request.callbacks.client_identity = Some(match &request.callbacks.client_identity {
                Some(call) => Arc::new((**defaults).clone().overlay((**call).clone())),
                None => Arc::clone(defaults),
            });
        }
    }
}

impl Default for Models {
    fn default() -> Self {
        Self::new()
    }
}
