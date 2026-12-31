use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::extract::{RawPathParams, Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use axum::routing::any;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::assistant_keepalive;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::request_body::{DecodedJson, JsonObject};
use betterlite_error::proxy_exception::ProxyException;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject as ParamObject;
use betterlite_server_passthrough::passthrough_nvidia_relay::{
    ModelListPort, NvidiaDeployment, NvidiaRelayCall, NvidiaRelayPort, NvidiaRouteDeps,
    RequestBodyError, RequestBodyPort, nvidia_nim_proxy_route,
};
use betterlite_server_passthrough::passthrough_vertex_live::LiveModelPort as _;

use super::sockets::{decoded_endpoint, unauthenticated};
use crate::app::pass_through::llm_pipeline::router_hop::RouterHop;
use crate::app::pass_through::ports::live::LiveModelAdapter;
use crate::first_byte_sse::{ProducedResponse, StreamedResponse};
use crate::pass_through_lifecycle::handler::keepalive::CommentPingKeepalive;
use crate::passthrough_route_factory::ports::SseOpener as _;
use crate::passthrough_route_factory::sse::FirstByteSse;
use crate::passthrough_route_helpers::router_relay::{
    RouterRelayCall, RouterRelayDeps, relay_router_model,
};
use crate::passthrough_saas_routes::body::request_body_bytes;
use crate::passthrough_saas_routes::forward::exception_response;
use crate::request_form::{RequestFormBody, get_request_body};
use crate::saml_entrypoints::error::internal_error;

const UNREADABLE_BODY: &str = "the request body could not be read";

// a model group may be named like v1/files, so a method the native files and batches routes refuse still reaches the NIM relay with the decoded endpoint
pub fn nvidia_fallthrough(deps: Arc<NvidiaRouteDeps>) -> Router {
    Router::new()
        .route("/nvidia_nim/{*endpoint}", any(nvidia_endpoint))
        .with_state(deps)
}

async fn nvidia_endpoint(
    State(deps): State<Arc<NvidiaRouteDeps>>,
    _params: RawPathParams,
    request: Request,
) -> Response {
    let endpoint = decoded_endpoint(&request, &["/nvidia_nim/"]);
    match request.extensions().get::<UserAPIKeyAuth>().cloned() {
        Some(key) => nvidia_nim_proxy_route(&endpoint, request, &key, &deps).await,
        None => unauthenticated(),
    }
}

// llm_router.get_model_list(), read from the live router views on every call so a database sync's new deployments show
pub struct NimModels {
    pub live: LiveModelAdapter,
}

impl ModelListPort for NimModels {
    fn model_list(&self) -> Vec<NvidiaDeployment> {
        self.live
            .model_list()
            .into_iter()
            .map(|deployment| NvidiaDeployment {
                custom_llm_provider: param_text(&deployment.litellm_params, "custom_llm_provider"),
                model: param_text(&deployment.litellm_params, "model"),
                model_name: deployment.model_name,
            })
            .collect()
    }
}

fn param_text(params: &ParamObject, name: &str) -> Option<String> {
    match params.get(name) {
        Some(Json::Text(text)) => Some(text.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

// get_request_body: a JSON POST gives its object, and a form's text fields never carry the `is True` stream flag or reach the relay's json
pub struct NimBody;

#[async_trait]
impl RequestBodyPort for NimBody {
    async fn request_body(&self, request: &mut Request) -> Result<JsonObject, RequestBodyError> {
        let bytes = request_body_bytes(request)
            .await
            .map_err(|_answer| RequestBodyError {
                message: UNREADABLE_BODY.to_owned(),
            })?;
        let content_type = request
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let method = request.method().as_str();
        match get_request_body(method, content_type, &bytes, &ApiLimits::default()) {
            Ok(RequestFormBody::Json(DecodedJson::Parsed { body, .. })) => Ok(body),
            Ok(
                RequestFormBody::Empty
                | RequestFormBody::Form(_)
                | RequestFormBody::Json(DecodedJson::Unreadable(_)),
            ) => Ok(JsonObject::new()),
            Err(error) => Err(RequestBodyError {
                message: error.to_string(),
            }),
        }
    }
}

// open_sse_before_first_byte around _relay_router_model, which the router hop answers
pub struct NimRelay {
    pub hop: Option<Arc<RouterHop>>,
}

#[async_trait]
impl NvidiaRelayPort for NimRelay {
    fn is_streaming(&self, body: &JsonObject) -> bool {
        matches!(body.get("stream"), Some(JsonValue::Bool(true)))
    }

    async fn relay(&self, call: NvidiaRelayCall) -> Response {
        let Some(hop) = self.hop.as_ref().map(Arc::clone) else {
            tracing::error!("the NVIDIA NIM relay was called with no router installed");
            return internal_error();
        };
        let ping = call.ping_interval_seconds.clone();
        let produce =
            Box::pin(async move { Ok::<_, Box<ProxyException>>(relayed_reply(&hop, call).await) });
        FirstByteSse
            .open(produce, ping)
            .await
            .unwrap_or_else(|exception| exception_response(&exception))
    }
}

// _relay_router_model reads litellm.sse_keepalive_ping_interval_seconds, the value the route passes for a streaming call
async fn relayed_reply(hop: &RouterHop, call: NvidiaRelayCall) -> ProducedResponse {
    let settings = assistant_keepalive::Settings {
        // ast-grep-ignore: no-long-names - the config field keeps the name of LiteLLM's litellm_settings key
        sse_keepalive_ping_interval_seconds: call.ping_interval_seconds,
        deployments: Vec::new(),
    };
    let deps = RouterRelayDeps {
        router: hop,
        keepalive: &CommentPingKeepalive,
        settings: &settings,
    };
    let relayed = RouterRelayCall {
        model: &call.model_group,
        endpoint: &call.endpoint,
        request: call.request,
        body: &call.body,
        streaming: call.streaming,
        auth: &call.key,
    };
    let answer = Box::pin(relay_router_model(&deps, relayed)).await;
    late_reply(answer, call.streaming)
}

// a late answer replays a StreamingResponse's body, and any other answer is framed whole
#[must_use]
pub fn late_reply(answer: Response, streaming: bool) -> ProducedResponse {
    if streaming && answer.status().is_success() {
        return ProducedResponse::Streaming(StreamedResponse::relayed(answer, "NVIDIA NIM"));
    }
    ProducedResponse::Plain(answer)
}
