use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::Method;
use axum::http::header::{CONTENT_LENGTH, CONTENT_TYPE};
use axum::response::Response;
use betterlite_config::sections::request_body::Settings as RequestBodySettings;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{
    JsonObject, MediaTypeKind, ParsedBody, RequestBodyInput, classify_media_type,
};
use betterlite_server_passthrough::passthrough_azure_milvus::{
    AzureMilvusDeps, AzureRouterPort, BodyError, RequestBodyPort, azure_milvus_router,
};
use betterlite_server_passthrough::passthrough_openai_routes::ports::{
    PassThroughRoutePort, RouteCall, RouteParams,
};

use super::azure_router::AzureRouter;
use crate::app::pass_through::configured::answers::exception_response;
use crate::app::pass_through::ports::vector::access::VectorAccessAdapter;
use crate::app::pass_through::ports::vector::{VectorProviderAdapter, VectorRegistryAdapter};
use crate::app::pass_through::routes::deps::{PassThroughState, RequestRoutes};
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::passthrough_route_factory::EndpointCall;
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::passthrough_saas_routes::body::request_body_bytes;
use crate::passthrough_saas_routes::forward::route_params;
use crate::request_body::read_request_body;
use crate::request_form::RequestFormError;

const UNREADABLE_BODY: &str = "the request body could not be read";

// B3624's /azure, /azure_ai and /milvus routes over ps; the router hop is None while no router is installed, as llm_router is
pub(super) fn azure_router(ps: &PassThroughState) -> Router {
    let ports = &ps.ports;
    let sections = &ps.config.sections;
    let keepalive = &sections.assistant_keepalive;
    // ast-grep-ignore: no-long-names - the field keeps the name of LiteLLM's litellm_settings key, declared in betterlite-config
    let ping_interval_seconds = keepalive.sse_keepalive_ping_interval_seconds.clone();
    let router = ps
        .pipeline
        .router_hop
        .as_ref()
        .map(|hop| -> Arc<dyn AzureRouterPort> {
            Arc::new(AzureRouter {
                hop: Arc::clone(hop),
                views: Arc::clone(&ps.pipeline.processor.processor.views.views),
                keepalive: keepalive.clone(),
            })
        });
    let credentials = &ps.registries.credentials;
    let secrets = credentials
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .secrets
        .clone();
    azure_milvus_router(AzureMilvusDeps {
        handler: Arc::new(HandlerRoute {
            routes: Arc::<RequestRoutes>::clone(&ps.routes),
        }),
        router,
        registry: Arc::<VectorRegistryAdapter>::clone(&ports.vector_registry),
        access: Arc::<VectorAccessAdapter>::clone(&ports.vector_access),
        provider: Arc::<VectorProviderAdapter>::clone(&ports.vector_providers),
        body: Arc::new(StoredBody {
            settings: sections.request_body,
        }),
        credentials: Arc::new(SharedEndpointRouter {
            router: Arc::clone(credentials),
            secrets,
        }),
        ping_interval_seconds,
    })
}

// create_pass_through_route over the server's one handler, and openai_exception_handler for what it raises
pub struct HandlerRoute {
    pub routes: Arc<dyn PassThroughRoutes>,
}

#[async_trait]
impl PassThroughRoutePort for HandlerRoute {
    async fn call_route(&self, params: RouteParams, call: RouteCall<'_>) -> Response {
        let route = route_params(
            params.endpoint,
            params.target,
            params.custom_headers,
            params.custom_llm_provider.as_deref(),
            Some(params.is_streaming_request),
        );
        let endpoint = EndpointCall {
            request: call.request,
            response: call.response,
            auth: call.key,
            subpath: None,
        };
        match self.routes.call_route(route, endpoint).await {
            Ok(response) => response,
            Err(exception) => exception_response(&exception),
        }
    }
}

// get_request_body and _safe_set_request_parsed_body over the bytes the pass-through handler reads next; only a POST has a body
pub struct StoredBody {
    pub settings: RequestBodySettings,
}

#[async_trait]
impl RequestBodyPort for StoredBody {
    async fn request_body(&self, request: &mut Request) -> Result<JsonObject, BodyError> {
        if request.method() != Method::POST {
            return Ok(JsonObject::new());
        }
        let content_type = request
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        match classify_media_type(&content_type) {
            MediaTypeKind::Json | MediaTypeKind::Form => {}
            MediaTypeKind::Binary | MediaTypeKind::Other => {
                return Err(BodyError {
                    message: RequestFormError::UnsupportedContentType(content_type).to_string(),
                    facts: None,
                });
            }
        }
        let limits = ApiLimits::default();
        // the auth stage keeps its input only when its own read succeeded, so a body it could not decode is read here
        let read = if let Some(input) = request.extensions().get::<RequestBodyInput>() {
            read_request_body(input, &self.settings, &limits)
        } else {
            let bytes = request_body_bytes(request)
                .await
                .map_err(|_answer| BodyError {
                    message: UNREADABLE_BODY.to_owned(),
                    facts: None,
                })?;
            let input = RequestBodyInput {
                method: Method::POST.as_str().to_owned(),
                route_path: request.uri().path().to_owned(),
                headers: BTreeMap::from([(CONTENT_TYPE.as_str().to_owned(), content_type)]),
                query_params: BTreeMap::new(),
                body: bytes.to_vec(),
                client_requested_model: None,
                cached_body: None,
                form_fields: None,
            };
            read_request_body(&input, &self.settings, &limits)
        };
        read.map(|result| result.body).map_err(|error| BodyError {
            message: error.to_string(),
            facts: Some(error.facts()),
        })
    }

    fn set_parsed_body(&self, request: &mut Request, body: &JsonObject) {
        let bytes = match serde_json::to_vec(body) {
            Ok(bytes) => bytes,
            Err(error) => {
                tracing::warn!(%error, "the rewritten pass-through body could not be encoded");
                return;
            }
        };
        if let Some(input) = request.extensions_mut().get_mut::<RequestBodyInput>() {
            input.body.clone_from(&bytes);
            input.cached_body = Some(ParsedBody::from_client_body(body.clone()));
        }
        request.headers_mut().remove(CONTENT_LENGTH);
        *request.body_mut() = Body::from(bytes);
    }
}
