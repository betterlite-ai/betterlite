use std::sync::Arc;

use async_trait::async_trait;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse as _, Response};
use axum::routing::get;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_core::api::request_body::{ErrorFacts, JsonObject};
use betterlite_core::api::vector_store_access::store::ManagedVectorStore;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::Serialize;

use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::passthrough_openai_routes::helpers::{MISSING_AUTHENTICATION, internal_error};
use crate::passthrough_openai_routes::ports::PassThroughRoutePort;

pub mod azure;
pub mod milvus;
mod tests;

// the two vector store providers the routes resolve a config for
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorProvider {
    Milvus,
    AzureAi,
}

// the index fields both routes read: LiteLLM's index_object.litellm_params
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VectorStoreIndex {
    pub vector_store_name: String,
    pub vector_store_index: String,
}

pub trait VectorRegistryPort: Send + Sync {
    fn has_index_registry(&self) -> bool;
    fn has_store_registry(&self) -> bool;
    fn is_index(&self, name: &str) -> bool;
    fn index_by_name(&self, name: &str) -> Option<VectorStoreIndex>;
    fn store_by_name(&self, vector_store_name: &str) -> Option<ManagedVectorStore>;
}

// an HTTPException's status and detail, raised by a vector store access check
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{detail}")]
pub struct AccessError {
    pub status: u16,
    pub detail: String,
}

#[async_trait]
pub trait VectorAccessPort: Send + Sync {
    async fn assert_store_access(
        &self,
        store: &ManagedVectorStore,
        key: &UserAPIKeyAuth,
    ) -> Result<(), AccessError>;
    fn check_index_endpoint(
        &self,
        provider: VectorProvider,
        index_name: &str,
        request: &Request,
        key: &UserAPIKeyAuth,
    ) -> Result<(), AccessError>;
    fn assert_admin_for_index_create(&self, key: &UserAPIKeyAuth) -> Result<(), AccessError>;
}

// the ValueError a provider config raises when it cannot build credentials or a base URL
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct ProviderError {
    pub message: String,
}

// the vector store litellm_params fields the provider configs read
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub struct VectorStoreParams {
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub azure_search_service_name: Option<String>,
}

pub trait VectorProviderPort: Send + Sync {
    fn has_config(&self, provider: VectorProvider) -> bool;
    fn auth_headers(
        &self,
        provider: VectorProvider,
        litellm_params: &VectorStoreParams,
    ) -> Result<IndexMap<String, String>, ProviderError>;
    fn complete_url(
        &self,
        provider: VectorProvider,
        litellm_params: &VectorStoreParams,
    ) -> Result<String, ProviderError>;
    fn target_url(&self, base: &str, endpoint: &str) -> Result<String, ProviderError>;
}

// a get_request_body failure: B1101's request-body facts answer their status, anything else reaches the internal path
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct BodyError {
    pub message: String,
    pub facts: Option<ErrorFacts>,
}

#[async_trait]
pub trait RequestBodyPort: Send + Sync {
    async fn request_body(&self, request: &mut Request) -> Result<JsonObject, BodyError>;
    fn set_parsed_body(&self, request: &mut Request, body: &JsonObject);
}

pub struct AzureRelayCall {
    pub model: String,
    pub endpoint: String,
    pub request: Request,
    pub body: JsonObject,
    pub streaming: bool,
    pub ping_interval_seconds: Option<PingSetting>,
    pub key: UserAPIKeyAuth,
}

#[async_trait]
pub trait AzureRouterPort: Send + Sync {
    fn uses_router_model(&self, model: &str) -> bool;
    fn is_streaming(&self, body: &JsonObject) -> bool;
    fn models_served_by_group(&self, model: &str) -> Vec<String>;
    // relay_router_model with open_sse_before_first_byte around it when the call streams
    async fn relay(&self, call: AzureRelayCall) -> Response;
}

pub struct AzureMilvusDeps {
    pub handler: Arc<dyn PassThroughRoutePort>,
    pub router: Option<Arc<dyn AzureRouterPort>>,
    pub registry: Arc<dyn VectorRegistryPort>,
    pub access: Arc<dyn VectorAccessPort>,
    pub provider: Arc<dyn VectorProviderPort>,
    pub body: Arc<dyn RequestBodyPort>,
    pub credentials: Arc<PassthroughEndpointRouter>,
    pub ping_interval_seconds: Option<PingSetting>,
}

pub fn azure_milvus_router(deps: AzureMilvusDeps) -> Router {
    let state = Arc::new(deps);
    Router::new()
        .route(
            "/azure/{*endpoint}",
            get(proxy).post(proxy).put(proxy).delete(proxy).patch(proxy),
        )
        .route(
            "/azure_ai/{*endpoint}",
            get(proxy).post(proxy).put(proxy).delete(proxy).patch(proxy),
        )
        .route(
            "/milvus/{*endpoint}",
            get(proxy).post(proxy).put(proxy).delete(proxy).patch(proxy),
        )
        .with_state(state)
}

async fn proxy(
    State(deps): State<Arc<AzureMilvusDeps>>,
    Path(endpoint): Path<String>,
    request: Request,
) -> Response {
    let Some(key) = request.extensions().get::<UserAPIKeyAuth>().cloned() else {
        return internal_error(MISSING_AUTHENTICATION);
    };
    let response = Response::new(Body::empty());
    if request.uri().path().starts_with("/milvus/") {
        milvus::milvus_proxy_route(&endpoint, request, response, &key, &deps).await
    } else {
        azure::azure_proxy_route(&endpoint, request, response, &key, &deps).await
    }
}

#[derive(Serialize)]
struct DetailBody<'body> {
    detail: &'body str,
}

#[derive(Serialize)]
struct BodyFailure<'body> {
    error: BodyFailureDetail<'body>,
}

#[derive(Serialize)]
struct BodyFailureDetail<'body> {
    message: &'body str,
    #[serde(rename = "type")]
    error_type: &'static str,
    param: &'static str,
    code: &'static str,
}

// B1101's request-body facts answer with their status and wire type, anything else stays a 500
fn body_error_response(error: &BodyError) -> Response {
    let Some(facts) = error.facts else {
        return internal_error(&error.message);
    };
    let body = BodyFailure {
        error: BodyFailureDetail {
            message: &error.message,
            error_type: facts.error_type,
            param: facts.param,
            code: facts.code,
        },
    };
    let status = StatusCode::from_u16(facts.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(body)).into_response()
}

// an HTTPException from a vector store access check answers with its status and detail
fn access_response(error: &AccessError) -> Response {
    let status = StatusCode::from_u16(error.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (
        status,
        Json(DetailBody {
            detail: &error.detail,
        }),
    )
        .into_response()
}

// json.loads of the stored litellm_params: its fields, or none when the column holds no object
fn store_params(store: &ManagedVectorStore) -> VectorStoreParams {
    let Some(params) = store.0.litellm_params.as_ref() else {
        return VectorStoreParams::default();
    };
    serde_json::from_value(params.clone()).unwrap_or_default()
}
