mod cost;
pub(crate) mod release;
mod tests;

use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use axum::http::request::Parts;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_redact::secret::Redactor;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_tokenizer::count::Counter;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;

use self::cost::cost_injection;
use self::release::ProxyReservationRelease;
use super::chat_stream::logging::{ChatRequestLogging, disconnect_cleanup};
use super::stream_generator::hooks::ProxyStreamHooks;
use super::stream_generator::native::{ArmedStream, NativeLog};
use super::stream_generator::proxy_stream_hooks;
use crate::api::anthropic_messages_routes::state::MessagesStreams;
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::shared_stream::call::{SharedCall, StreamAbort};
use crate::shared_stream::generator::{DEFAULT_LIMITS, SharedStreamGenerator};
use crate::shared_stream::ports::CostInjection;
use crate::shared_stream::sse::Emitted;
use crate::sse_data_generator::types::StreamCleanup;
use crate::state::ServerState;

const CALL_ID_KEY: &str = "litellm_call_id";

// B9720's generator with the proxy's ports, built per stream since B8632's hooks read the callbacks when the stream starts
pub(crate) async fn shared_stream_generator(
    ports: &ProxyMessagesStreams,
    cleanup: Arc<dyn StreamCleanup<UserAPIKeyAuth>>,
    reservation: Option<ReservationHandle>,
    parking: Option<Arc<RequestParking>>,
    cost: Option<Arc<dyn CostInjection>>,
) -> SharedStreamGenerator<UserAPIKeyAuth, ProxyStreamHooks> {
    let state = &ports.state;
    let hooks = proxy_stream_hooks(state, parking).await;
    let release = ProxyReservationRelease {
        settlement: state.shared.budget.settlement(),
        tracker: state.shared.http.tracker.clone(),
        reservation,
    };
    SharedStreamGenerator {
        hooks: Arc::new(hooks),
        reservation: Arc::new(release),
        cleanup,
        cost,
        redactor: ports.redactor.as_ref().map(Arc::clone),
        limits: DEFAULT_LIMITS,
        anthropic_ping: Some(state.config.sections.anthropic_sse_ping.interval.clone()),
    }
}

// The /v1/messages streams on the production generator, with B8633's cleanup for the call the request data names
pub(crate) struct ProxyMessagesStreams {
    pub(crate) state: Arc<ServerState>,
    // the client redactor the route builds once, None when it could not be built
    pub(crate) redactor: Option<Arc<Redactor>>,
    // read once where the route is built, since a secret manager read blocks and serve runs on the async path
    pub(crate) ptu_cost_attribution: bool,
}

#[async_trait]
impl MessagesStreams for ProxyMessagesStreams {
    async fn serve(
        &self,
        mut call: SharedCall<UserAPIKeyAuth>,
        client_model: Option<&str>,
    ) -> BoxStream<'static, Result<Emitted, StreamAbort>> {
        let reservation = call.request.as_ref().and_then(stamped_reservation);
        let native = call
            .request
            .as_mut()
            .and_then(|parts| parts.extensions.remove::<NativeLog>());
        let counter = call
            .request
            .as_ref()
            .and_then(|parts| parts.extensions.get::<Arc<Counter>>());
        let cost = cost_injection(&self.state, counter, self.ptu_cost_attribution);
        let armed = match native {
            Some(log) => {
                log.arm(&self.state, counter, &call.key, &call.request_data)
                    .await
            }
            None => None,
        };
        let (cleanup, parking) = match armed {
            Some(ArmedStream { parking, cleanup }) => {
                // Both the routed and direct iterators are already boxed. Bind only their polls to this request.
                let context = Context::current_with_value(Arc::downgrade(&parking));
                call.source.items = call.source.items.with_context(context).boxed();
                (cleanup, Some(parking))
            }
            None => {
                let call_id = match call.request_data.get(CALL_ID_KEY) {
                    Some(Json::Text(id)) => id.as_str(),
                    _ => "",
                };
                (self.unarmed_cleanup(call_id), None)
            }
        };
        let generator = shared_stream_generator(self, cleanup, reservation, parking, cost).await;
        generator.messages_stream(call, client_model)
    }
}

impl ProxyMessagesStreams {
    fn unarmed_cleanup(&self, call_id: &str) -> Arc<dyn StreamCleanup<UserAPIKeyAuth>> {
        let logging = Arc::new(ChatRequestLogging {
            logged: None,
            tracker: self.state.shared.http.tracker.clone(),
            now: SystemTime::now,
        });
        Arc::new(disconnect_cleanup(&self.state, logging, call_id))
    }
}

// user_api_key_dict.budget_reservation: the release layer still owns the slot, so the stream reads a handle sharing its state
fn stamped_reservation(parts: &Parts) -> Option<ReservationHandle> {
    let slot = parts
        .extensions
        .get::<ReservationSlot<ReservationHandle>>()?;
    slot.0
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}
