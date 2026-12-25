use std::mem;
use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::passthrough_policies::query_merge::QueryParameters;
use bytes::Bytes;
use indexmap::IndexMap;
use rust_decimal::Decimal;
use uuid::Uuid;

use self::ports::{Adapters, CompletionService, PassThroughRelay, SseOpener};
use crate::auth::body_buffering::max_body_bytes;
use crate::pass_through_lifecycle::handler::PassThroughHandler;
use crate::passthrough::ENDPOINT_MARKER;

mod completion;
mod failure;
pub mod ports;
pub mod relay;
pub mod sse;
pub mod state;
#[cfg(any(test, feature = "testing"))]
#[path = "passthrough_route_factory/tests/testing.rs"]
pub mod testing;
mod tests;

// create_pass_through_route's arguments, the final params a registered entry resolved to
pub struct PassThroughRouteParams {
    pub endpoint: String,
    pub target: String,
    pub custom_headers: HeaderMap,
    pub forward_headers: Option<bool>,
    pub merge_query_params: Option<bool>,
    pub include_subpath: Option<bool>,
    pub cost_per_request: Option<Decimal>,
    pub custom_llm_provider: Option<String>,
    pub is_streaming_request: Option<bool>,
    pub query_params: Option<IndexMap<String, String>>,
    pub default_query_params: Option<QueryParameters>,
    pub guardrails: Option<Json>,
    pub config_file_path: Option<String>,
    pub timeout: Option<f64>,
}

// one request through an endpoint: the FastAPI arguments, with the auth FastAPI injected
pub struct EndpointCall<'request> {
    pub request: &'request mut Request,
    pub response: Response,
    pub auth: &'request UserAPIKeyAuth,
    pub subpath: Option<&'request str>,
}

// setattr(endpoint_func, LITELLM_PASS_THROUGH_ENDPOINT_MARKER, True) for auth endpoint discovery
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointMarker {
    pub attribute: &'static str,
    pub value: bool,
}

// the endpoint_func the factory built: the handler branch or the pass_through_request branch
pub enum EndpointKind {
    Adapter {
        adapter_id: String,
        completion: Arc<CompletionService>,
    },
    Url(Box<relay::UrlBranch>),
}

pub struct PassThroughEndpoint {
    pub kind: EndpointKind,
    pub marker: EndpointMarker,
}

// everything both factory entry points close over besides the handler itself
pub struct FactoryParts {
    pub completion: Arc<CompletionService>,
    pub adapters: Arc<dyn Adapters>,
    pub sse: Arc<dyn SseOpener>,
    pub ping_interval_seconds: Option<PingSetting>,
}

// the server's one PassThroughHandler, cloned into every URL endpoint the factory returns
pub struct RouteFactoryDeps {
    pub handler: Arc<PassThroughHandler>,
    pub parts: FactoryParts,
}

// the same factory over the relay port, for tests and the oracle
pub struct EndpointDeps {
    pub relay: Arc<dyn PassThroughRelay>,
    pub parts: FactoryParts,
}

#[must_use]
pub fn create_pass_through_route(
    deps: RouteFactoryDeps,
    params: PassThroughRouteParams,
) -> PassThroughEndpoint {
    let relay = Arc::clone(&deps.handler);
    create_endpoint(
        EndpointDeps {
            relay,
            parts: deps.parts,
        },
        params,
    )
}

// what the URL branch closes over, for the targets get_instance_fn does not resolve
#[derive(Clone)]
pub struct UrlEndpoints {
    pub relay: Arc<dyn PassThroughRelay>,
    pub sse: Arc<dyn SseOpener>,
    pub ping_interval_seconds: Option<PingSetting>,
}

impl UrlEndpoints {
    // create_pass_through_route's except branch: the endpoint relays the request to the target URL
    #[must_use]
    pub fn endpoint(&self, params: PassThroughRouteParams) -> PassThroughEndpoint {
        PassThroughEndpoint {
            kind: EndpointKind::Url(Box::new(relay::UrlBranch {
                params,
                relay: Arc::clone(&self.relay),
                sse: Arc::clone(&self.sse),
                ping_interval_seconds: self.ping_interval_seconds.clone(),
            })),
            marker: MARKER,
        }
    }
}

const MARKER: EndpointMarker = EndpointMarker {
    attribute: ENDPOINT_MARKER,
    value: true,
};

// a target get_instance_fn resolves becomes the adapter endpoint; any other target is a URL
#[must_use]
pub fn create_endpoint(deps: EndpointDeps, params: PassThroughRouteParams) -> PassThroughEndpoint {
    let resolved = deps
        .parts
        .adapters
        .resolve(&params.target, params.config_file_path.as_deref());
    let Some(adapter) = resolved else {
        let urls = UrlEndpoints {
            relay: deps.relay,
            sse: deps.parts.sse,
            ping_interval_seconds: deps.parts.ping_interval_seconds,
        };
        return urls.endpoint(params);
    };
    let adapter_id = Uuid::new_v4().to_string();
    deps.parts.adapters.install(&adapter_id, adapter);
    PassThroughEndpoint {
        kind: EndpointKind::Adapter {
            adapter_id,
            completion: deps.parts.completion,
        },
        marker: MARKER,
    }
}

impl PassThroughEndpoint {
    pub async fn call(&self, call: EndpointCall<'_>) -> Result<Response, Box<ProxyException>> {
        match &self.kind {
            EndpointKind::Adapter {
                adapter_id,
                completion,
            } => completion::chat_completion_endpoint(completion, adapter_id, call).await,
            EndpointKind::Url(branch) => relay::call_url(branch, call).await,
        }
    }
}

// await request.body(): the one read of the body both branches share
pub(crate) async fn read_request_body(request: &mut Request) -> Result<Bytes, Box<ProxyException>> {
    let limit = max_body_bytes(request);
    let body = mem::take(request.body_mut());
    to_bytes(body, limit).await.map_err(|source| {
        failure::with_status(
            format!("the request body could not be read: {source}"),
            400_u16,
        )
    })
}
