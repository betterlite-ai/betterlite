use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, Uri};
use betterlite_openai::chat::response::ChatResponse;
use betterlite_redis::request_batch::lock;
use betterlite_server_mcp::lens_billing::completion::{BillingError, ChatAnswer, ChatRunner};
use betterlite_server_mcp::lens_billing::internal_request::{CHAT_PATH, InternalRequest};
use betterlite_server_mcp::lens_inference::request_body::AnalysisBody;
use tower::ServiceExt as _;

use super::billing::{chat_refusal, internal_error, request_headers};
use crate::state::ServerState;

const COST_HEADER: &str = "x-litellm-response-cost";
const NO_CALLER: &str = "the Lens chat call ran before its key was authorized";

// base_process_llm_request: the proxy's own chat route, entered past the key layer under the identity authorize resolved
pub(crate) struct ServerChat {
    pub(crate) server: Arc<ServerState>,
    pub(crate) chat: Router,
}

impl ServerChat {
    // the extensions the key layer leaves on an authorized chat request, which the chat route and its pre-call step read
    fn chat_request(&self, request: &InternalRequest) -> Result<Request<Body>, BillingError> {
        let stamped = lock(&request.caller.0).clone();
        let Some(caller) = stamped else {
            return Err(internal_error(NO_CALLER));
        };
        let mut call = Request::new(Body::from(request.body.clone()));
        *call.method_mut() = Method::POST;
        *call.uri_mut() = Uri::from_static(CHAT_PATH);
        *call.headers_mut() = request_headers(request)?;
        let extensions = call.extensions_mut();
        extensions.insert(Arc::clone(&self.server));
        extensions.insert(caller.principal);
        extensions.insert(caller.token);
        extensions.insert(self.server.shared.http.tracker.clone());
        if let Some(peer) = client_address(request) {
            extensions.insert(ConnectInfo(peer));
        }
        Ok(call)
    }
}

// the scope's client tuple, which build_request leaves out when get_mcp_client_ip answers nothing
fn client_address(request: &InternalRequest) -> Option<SocketAddr> {
    let (host, port) = request.client.as_ref()?;
    let address = host.parse::<IpAddr>().ok()?;
    Some(SocketAddr::new(address, *port))
}

#[async_trait]
impl ChatRunner for ServerChat {
    async fn run(
        &self,
        request: &InternalRequest,
        _data: &AnalysisBody<'_>,
    ) -> Result<ChatAnswer, BillingError> {
        let call = self.chat_request(request)?;
        let Ok(response) = Router::clone(&self.chat).oneshot(call).await;
        let billed_cost = response
            .headers()
            .get(COST_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        if !response.status().is_success() {
            return Err(chat_refusal(response).await);
        }
        let bytes = to_bytes(response.into_body(), usize::MAX)
            .await
            .map_err(|error| internal_error(&error.to_string()))?;
        // TypeAdapter(ModelResponse).validate_python: a reply that is no chat completion fails the call
        let completion = serde_json::from_slice::<ChatResponse>(&bytes)
            .map_err(|error| internal_error(&error.to_string()))?;
        Ok(ChatAnswer {
            response: completion,
            billed_cost,
        })
    }
}
