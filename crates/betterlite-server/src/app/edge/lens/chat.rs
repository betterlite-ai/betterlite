use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, Uri};
use axum::response::Response;
use betterlite_auth::auth_key_validation::request_identity::request_identity;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_logging::clickhouse::clickhouse_logging::context::LensInternal;
use betterlite_logging::otel::logger::v2::RequestTraceSource as _;
use betterlite_logging::otel::proxy_runtime::slot::{enter_message_slot, seal_logging_context};
use betterlite_logging::otel::proxy_runtime::sources::ProxyTraceSources;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_redis::request_batch::lock;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_mcp::lens_billing::completion::{
    BillingError, ChatAnswer, ChatRunner, OutboundError,
};
use betterlite_server_mcp::lens_billing::internal_request::{CHAT_PATH, InternalRequest};
use betterlite_server_mcp::lens_inference::request_body::AnalysisBody;
use opentelemetry::Context;
use tower::ServiceExt as _;

use super::billing::{ANSWER_LIMIT, Identities, header_map, refusal};
use super::worker_call::WorkerCall;
use crate::state::ServerState;
use crate::virtual_key_auth::internal_job::Authorized;
use crate::virtual_key_auth::project_principal;

pub(crate) const COST_HEADER: &str = "x-litellm-response-cost";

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
    let worker = Context::map_current(|context| context.get::<WorkerCall>().cloned());
    let (target, root_path) = worker.map_or((None, None), |held| (held.target, held.root_path));
    if let Some(found) = target {
        outbound.extensions_mut().insert(found);
    }
    if let Some(found) = root_path {
        outbound.extensions_mut().insert(found);
    }
    Ok(outbound)
}

// A worker can already have a sealed logging slot. Authorization and chat each need the private analysis context.
pub(super) async fn analysis_scope<F: Future>(
    server: &ServerState,
    request: &InternalRequest,
    context: Context,
    call: F,
) -> F::Output {
    let trace = ProxyTraceSources::new(&server.shared.environment).trace_context();
    let inherited = context
        .with_value(*lock(&request.privacy.0))
        .with_value(LensInternal);
    enter_message_slot(trace, inherited, async {
        seal_logging_context(Context::current());
        call.await
    })
    .await
}

// The key's JSON view deliberately omits its budget stamp. Carry it privately to success logging instead.
pub(crate) struct ChatReservation {
    pub handle: ReservationHandle,
    pub stamp: Json,
}

fn chat_context(
    call: &mut Request<Body>,
    authorized: &mut Authorized,
) -> Result<Context, BillingError> {
    let context = Context::current();
    let Some(handle) = authorized.reservation.as_ref() else {
        return Ok(context);
    };
    let slot = context
        .get::<ReservationSlot<ReservationHandle>>()
        .cloned()
        .unwrap_or_else(|| {
            let local = ReservationSlot::default();
            local.set(handle.clone());
            local
        });
    call.extensions_mut().insert(slot);
    let Some(payload) = request_identity(&mut authorized.token).reservation.as_ref() else {
        return Ok(context);
    };
    let stamp = serde_json::to_string(payload)
        .and_then(|text| serde_json::from_str(&text))
        .map_err(|error| BillingError::Http {
            status: 500,
            detail: format!("invalid analysis budget reservation: {error}"),
        })?;
    Ok(context.with_value(ChatReservation {
        handle: handle.clone(),
        stamp,
    }))
}

impl LoopbackChat {
    fn recovered_principal(
        &self,
        request: &InternalRequest,
        headers: &HeaderMap,
        token: &UserAPIKeyAuth,
    ) -> Result<AuthContext, BillingError> {
        let peer = request
            .client
            .as_ref()
            .map(|(address, _port)| address.as_str());
        project_principal(&self.server, token, peer, &request.scheme, headers).map_err(|error| {
            BillingError::Http {
                status: 500,
                detail: error.to_string(),
            }
        })
    }
}

async fn chat_answer(reply: Response) -> Result<ChatAnswer, BillingError> {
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

#[async_trait]
impl ChatRunner for LoopbackChat {
    async fn run(
        &self,
        request: &InternalRequest,
        _data: &AnalysisBody<'_>,
    ) -> Result<ChatAnswer, BillingError> {
        let Some(mut authorized) = self.identities.take(request) else {
            return Err(BillingError::Http {
                status: 401,
                detail: "the analysis key was not authorized for this request".to_owned(),
            });
        };
        let mut call = outbound(request)?;
        let context = chat_context(&mut call, &mut authorized)?;
        let principal = match authorized.principal {
            Some(projected) => projected,
            None => self.recovered_principal(request, call.headers(), &authorized.token)?,
        };
        call.extensions_mut().insert(Arc::clone(&self.server));
        call.extensions_mut().insert(authorized.token);
        call.extensions_mut().insert(principal);
        let reply_future = Router::clone(&self.chat).oneshot(call);
        let Ok(reply) = analysis_scope(&self.server, request, context, reply_future).await;
        // _handle_llm_api_exception raises the route's ProxyException, so the worker answers with the same error
        if !reply.status().is_success() {
            return Err(refusal(reply).await);
        }
        chat_answer(reply).await
    }
}
