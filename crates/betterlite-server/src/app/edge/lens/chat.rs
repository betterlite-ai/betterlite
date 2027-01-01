use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{Method, Request, Uri};
use betterlite_auth::auth_admission::principal::PrincipalRequest;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_redis::request_batch::lock;
use betterlite_server_mcp::lens_billing::completion::{BillingError, ChatAnswer, ChatRunner};
use betterlite_server_mcp::lens_billing::internal_request::{CHAT_PATH, InternalRequest};
use betterlite_server_mcp::lens_inference::request_body::AnalysisBody;
use opentelemetry::Context;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::billing::{Identities, OutboundError, header_map};
use super::worker_call::WorkerCall;
use crate::state::ServerState;
use crate::virtual_key_auth::ports::PrincipalProjection as _;

pub(crate) const COST_HEADER: &str = "x-litellm-response-cost";
// 16 MiB: a non-streaming completion capped at 4096 tokens stays far below this
const ANSWER_LIMIT: usize = 16_777_216;

#[derive(Deserialize)]
struct ErrorText {
    message: String,
}

#[derive(Deserialize)]
struct ErrorEnvelope {
    error: ErrorText,
}

// base_process_llm_request: the chat route's own pipeline, run in process for the identity the authorizer parked
pub struct LoopbackChat {
    pub chat: Router,
    pub server: Arc<ServerState>,
    pub identities: Arc<Identities>,
}

pub(crate) fn outbound(request: &InternalRequest) -> Result<Request<Body>, OutboundError> {
    let mut outbound = Request::new(Body::from(request.body.clone()));
    *outbound.method_mut() = Method::POST;
    *outbound.uri_mut() = Uri::from_static(CHAT_PATH);
    *outbound.headers_mut() = header_map(request)?;
    let peer = request.client.as_ref().and_then(|(address, port)| {
        address
            .parse::<IpAddr>()
            .ok()
            .map(|ip| SocketAddr::new(ip, *port))
    });
    if let Some(address) = peer {
        outbound.extensions_mut().insert(ConnectInfo(address));
    }
    // inherit_message_logging_privacy(True) set this cell for the chat call, as the compaction child carries its own
    outbound.extensions_mut().insert(*lock(&request.privacy.0));
    Ok(outbound)
}

fn failed(status: u16, body: &[u8]) -> BillingError {
    let detail = serde_json::from_slice::<ErrorEnvelope>(body).map_or_else(
        |_error| String::from_utf8_lossy(body).into_owned(),
        |envelope| envelope.error.message,
    );
    BillingError::Http { status, detail }
}

#[async_trait]
impl ChatRunner for LoopbackChat {
    async fn run(
        &self,
        request: &InternalRequest,
        _data: &AnalysisBody<'_>,
    ) -> Result<ChatAnswer, BillingError> {
        let Some(authorized) = self.identities.take(request) else {
            return Err(BillingError::Http {
                status: 401,
                detail: "the analysis key was not authorized for this request".to_owned(),
            });
        };
        let mut call = outbound(request)?;
        // a recovered token comes back without a principal, so the hooks get the restricted identity projected from it
        let principal = match authorized.principal {
            Some(projected) => projected,
            None => {
                let principal_request = PrincipalRequest {
                    peer: request
                        .client
                        .as_ref()
                        .map(|(address, _port)| address.as_str()),
                    scheme: &request.scheme,
                    headers: call.headers(),
                    trusted_proxy_ranges: self
                        .server
                        .trusted_network
                        .settings
                        .trusted_proxy_ranges
                        .as_ref(),
                };
                self.server
                    .virtual_key_auth
                    .principal
                    .project(&principal_request, &authorized.token)
                    .map_err(|error| BillingError::Http {
                        status: 500,
                        detail: error.to_string(),
                    })?
            }
        };
        let worker = Context::map_current(|context| context.get::<WorkerCall>().cloned());
        let (target, root_path) = worker.map_or((None, None), |held| (held.target, held.root_path));
        if let Some(found) = target {
            call.extensions_mut().insert(found);
        }
        if let Some(found) = root_path {
            call.extensions_mut().insert(found);
        }
        call.extensions_mut().insert(Arc::clone(&self.server));
        call.extensions_mut().insert(authorized.token);
        call.extensions_mut().insert(principal);
        let Ok(reply) = Router::clone(&self.chat).oneshot(call).await;
        let status = reply.status();
        let billed_cost = reply
            .headers()
            .get(COST_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = to_bytes(reply.into_body(), ANSWER_LIMIT)
            .await
            .map_err(|error| BillingError::Http {
                status: 500,
                detail: error.to_string(),
            })?;
        if !status.is_success() {
            return Err(failed(status.as_u16(), &body));
        }
        let response =
            serde_json::from_slice::<ChatResponse>(&body).map_err(|error| BillingError::Http {
                status: 500,
                detail: error.to_string(),
            })?;
        Ok(ChatAnswer {
            response,
            billed_cost,
        })
    }
}
