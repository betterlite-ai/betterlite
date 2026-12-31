use std::convert::Infallible;
use std::sync::{Arc, PoisonError};

use async_stream::stream;
use axum::body::{Body, Bytes, to_bytes};
use axum::extract::{Request, State};
use axum::http::header::CONTENT_TYPE;
use axum::middleware::Next;
use axum::response::Response;
use betterlite_a2a::send_params::build_message_send_params;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::json::AgentJson;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_stream::MEDIA_TYPE;
use betterlite_proxy::agent_endpoints::a2a_stream::keepalive::PING;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_server_management::management_effects::wrapper::default_management_auth;
use betterlite_server_mcp::agent_endpoints::a2a_routes::Invocation;
use betterlite_server_mcp::agent_endpoints::a2a_routes::request::read_call;
use futures_util::StreamExt as _;
use futures_util::stream::iter;
use tokio_util::task::TaskTracker;

use crate::app::inference::shared_stream_ports::PerStreamHooks;
use crate::app::inference::shared_stream_ports::release::ProxyReservationRelease;
use crate::app::pass_through::IntakeDone;
use crate::app::pass_through::routes::deps::HeldReservation;
use crate::budget_services::BudgetReleaser;
use crate::shared_stream::ports::ReservationRelease as _;
use crate::spend::settlement::ports::ReservationSettlement;

// the most the invoke handler reads of a body
const MAX_BODY_BYTES: usize = 0x0100_0000;

pub(super) struct StreamBudget {
    pub(super) settlement: Arc<dyn ReservationSettlement>,
    pub(super) releaser: Arc<BudgetReleaser>,
    pub(super) tracker: TaskTracker,
}

struct Pending {
    held: HeldReservation,
    key: UserAPIKeyAuth,
    budget: Arc<StreamBudget>,
    waiting: bool,
}

// The generator starts on first poll. The response owns the reservation even if the body is never polled.
pub(super) async fn hold_for_stream(
    State((budget, hooks)): State<(Arc<StreamBudget>, Arc<PerStreamHooks>)>,
    request: Request,
    next: Next,
) -> Response {
    let extensions = request.extensions();
    let slot = extensions
        .get::<ReservationSlot<ReservationHandle>>()
        .cloned();
    let caller = extensions
        .get::<AuthContext>()
        .and_then(|auth| auth.principal.source_key.0.clone());
    let (received, bytes) = intake(request).await;
    let response = next.run(received).await;
    if response
        .headers()
        .get(CONTENT_TYPE)
        .is_none_or(|value| value != MEDIA_TYPE)
    {
        return response;
    }
    let Ok(key) = default_management_auth(caller.as_ref()) else {
        return response;
    };
    if prebuilt_answer(&bytes, key.clone()) {
        return response;
    }
    hooks.prepare().await;
    hand_over(response, slot.as_ref(), key, budget)
}

fn hand_over(
    response: Response,
    slot: Option<&ReservationSlot<ReservationHandle>>,
    key: UserAPIKeyAuth,
    budget: Arc<StreamBudget>,
) -> Response {
    let taken = slot.and_then(|held| held.0.lock().unwrap_or_else(PoisonError::into_inner).take());
    let Some(handle) = taken else {
        return response;
    };
    let held = HeldReservation {
        handle: Some(handle),
        releaser: Arc::clone(&budget.releaser),
        tasks: budget.tracker.clone(),
    };
    let pending = Pending {
        held,
        key,
        budget,
        waiting: true,
    };
    response.map(|body| pending.attach(body))
}

// Key auth buffered the upload, so this read ends route_match's intake deadline and the agent call runs without it
async fn intake(request: Request) -> (Request, Bytes) {
    let (mut parts, body) = request.into_parts();
    let read = to_bytes(body, MAX_BODY_BYTES).await;
    if let Some(IntakeDone(done)) = parts.extensions.remove::<IntakeDone>() {
        done.notify_one();
    }
    match read {
        Ok(bytes) => (Request::from_parts(parts, Body::from(bytes.clone())), bytes),
        // the handler answers the read failure itself
        Err(error) => {
            let failed = Body::from_stream(iter([Err::<Bytes, _>(error)]));
            (Request::from_parts(parts, failed), Bytes::new())
        }
    }
}

// relay_message_stream answers params it cannot read with one frame and no generator, so the edge keeps that reservation
fn prebuilt_answer(bytes: &[u8], key: UserAPIKeyAuth) -> bool {
    let (parts, _empty) = Request::new(Body::empty()).into_parts();
    let mut call = Invocation {
        agent_id: String::new(),
        key,
        parts,
        data: JsonMap::new(),
        body_id: AgentJson::Null,
    };
    read_call::<Infallible>(&mut call, bytes).is_ok_and(|rpc| {
        rpc.method == "message/stream" && build_message_send_params(&rpc.params).is_err()
    })
}

impl Pending {
    fn attach(mut self, body: Body) -> Body {
        let mut frames = body.into_data_stream();
        Body::from_stream(stream! {
            while let Some(frame) = frames.next().await {
                // an error frame ends the body through the failure branch, not as a cancellation
                if !frame.as_ref().is_ok_and(|bytes| bytes.as_ref() == PING.as_bytes()) {
                    self.waiting = false;
                }
                yield frame;
            }
            self.waiting = false;
        })
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.waiting {
            let port = ProxyReservationRelease {
                settlement: Arc::clone(&self.budget.settlement),
                tracker: self.budget.tracker.clone(),
                reservation: self.held.handle.take(),
            };
            port.release_on_cancel(&self.key);
        }
    }
}
