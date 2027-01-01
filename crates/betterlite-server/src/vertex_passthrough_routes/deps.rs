use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::dev_auth_mode::AuthModeFlags;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_vertex::credential_sources::sdk::CredentialClock;
use betterlite_vertex::token_cache::executor::CredentialExecutor;
use secrecy::SecretString;
use tokio_util::task::TaskTracker;

use crate::pass_through_credentials::VertexPassThroughCredentials;
use crate::vertex_passthrough_auth::router_model::VertexDeploymentLookup;

// the proxy key check the route runs again with the api key string get_litellm_virtual_key names
#[async_trait]
pub trait VertexKeyAuth: Send + Sync {
    async fn authenticate(
        &self,
        api_key: &SecretString,
        request: &mut Request,
    ) -> Result<UserAPIKeyAuth, AuthFailure>;
}

// get_litellm_managed_vector_store and assert_user_can_access_vector_store, kept apart so the route resolves, then checks
#[async_trait]
pub trait VertexStoreAccess: Send + Sync {
    async fn managed_store(
        &self,
        vector_store_id: &str,
    ) -> Result<Option<ManagedVectorStore>, StoreAccessError>;

    async fn assert_access(
        &self,
        store: &ManagedVectorStore,
        auth: &UserAPIKeyAuth,
    ) -> Result<(), StoreAccessError>;
}

// passthrough_endpoint_router.get_vertex_credentials
#[async_trait]
pub trait VertexCredentialLookup: Send + Sync {
    async fn credentials(
        &self,
        project: Option<&str>,
        location: Option<&str>,
    ) -> Option<VertexPassThroughCredentials>;
}

pub struct VertexRelayCall<'call> {
    pub endpoint: &'call str,
    pub target: &'call str,
    pub custom_headers: HeaderMap,
    pub is_streaming: bool,
    pub request: &'call mut Request,
    pub response: Response,
    pub auth: &'call UserAPIKeyAuth,
}

// create_pass_through_route(...) and the call on the endpoint it built
#[async_trait]
pub trait VertexRelay: Send + Sync {
    async fn relay(&self, call: VertexRelayCall<'_>) -> Result<Response, RelayError>;
}

// the status and detail an HTTPException answer carries: a failed lookup is a 500, a denied caller a 403
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{detail}")]
pub struct StoreAccessError {
    pub status: u16,
    pub detail: String,
}

#[derive(Debug, thiserror::Error)]
pub enum RelayError {
    #[error(transparent)]
    Proxy(#[from] Box<ProxyException>),
    #[error("{0}")]
    Other(String),
}

pub struct VertexRouteDeps {
    pub key_auth: Arc<dyn VertexKeyAuth>,
    pub store_access: Arc<dyn VertexStoreAccess>,
    pub credentials: Arc<dyn VertexCredentialLookup>,
    pub deployment_lookup: Option<Arc<dyn VertexDeploymentLookup>>,
    pub relay: Arc<dyn VertexRelay>,
    pub resolution: VertexResolution,
    pub auth: VertexAuthParts,
}

// get_llm_provider's inputs, owned here because the resolution context borrows them for one call
#[derive(Clone, Default)]
pub struct VertexResolution {
    // the one live cost map, Shared.model_cost once B8608 mounts the routes
    pub model_cost: Arc<CatalogStore>,
    pub known_model_names: BTreeSet<String>,
    pub custom_providers: BTreeSet<String>,
    pub environment: BTreeMap<String, String>,
    pub registry: JSONProviderRegistry,
    pub policies: ProviderPolicies,
    pub globals: GlobalCredentials,
}

impl VertexResolution {
    // the caller loads the snapshot once per request, so one resolution never pairs two maps
    #[must_use]
    pub(crate) fn context<'call>(
        &'call self,
        snapshot: &'call CatalogSnapshot,
    ) -> ResolutionContext<'call> {
        ResolutionContext {
            catalog: snapshot.catalog.as_ref(),
            known_model_names: &self.known_model_names,
            custom_providers: &self.custom_providers,
            environment: &self.environment,
            registry: self.registry.clone(),
            policies: self.policies.clone(),
            globals: self.globals.clone(),
        }
    }
}

// _prepare_vertex_auth_headers' collaborators besides the request and the credentials
pub struct VertexAuthParts {
    pub clock: Arc<dyn CredentialClock>,
    pub executor: Arc<dyn CredentialExecutor>,
    pub tasks: TaskTracker,
    pub master_key: Option<SecretString>,
    pub auth_mode: AuthModeFlags,
    pub custom_auth_configured: bool,
    pub litellm_key_header_name: Option<String>,
    pub endpoint_headers: Vec<JsonObject>,
}
