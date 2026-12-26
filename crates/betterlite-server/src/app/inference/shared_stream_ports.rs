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
use futures_util::stream::BoxStream;

use self::cost::cost_injection;
use self::release::ProxyReservationRelease;
use super::chat_stream::logging::{ChatRequestLogging, disconnect_cleanup};
use super::stream_generator::hooks::ProxyStreamHooks;
use super::stream_generator::proxy_stream_hooks;
use crate::api::anthropic_messages_routes::state::MessagesStreams;
use crate::shared_stream::call::{SharedCall, StreamAbort};
use crate::shared_stream::generator::{DEFAULT_LIMITS, SharedStreamGenerator};
use crate::shared_stream::ports::CostInjection;
use crate::shared_stream::sse::Emitted;
use crate::sse_data_generator::types::StreamCleanup;
use crate::state::ServerState;

const CALL_ID_KEY: &str = "litellm_call_id";

// B9720's generator with the proxy's ports, built per stream since B8632's hooks read the callbacks when the stream starts
pub(crate) async fn shared_stream_generator(
    state: &ServerState,
    cleanup: Arc<dyn StreamCleanup<UserAPIKeyAuth>>,
    reservation: Option<ReservationHandle>,
    redactor: Option<Arc<Redactor>>,
    cost: Option<Arc<dyn CostInjection>>,
) -> SharedStreamGenerator<UserAPIKeyAuth, ProxyStreamHooks> {
    let hooks = proxy_stream_hooks(state, None).await;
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
        redactor,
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
        call: SharedCall<UserAPIKeyAuth>,
        client_model: Option<&str>,
    ) -> BoxStream<'static, Result<Emitted, StreamAbort>> {
        // the route keeps no logging object for its stream, so every logging port answers as LiteLLM's None does
        let logging = Arc::new(ChatRequestLogging {
            logged: None,
            tracker: self.state.shared.http.tracker.clone(),
            now: SystemTime::now,
        });
        let call_id = match call.request_data.get(CALL_ID_KEY) {
            Some(Json::Text(id)) => id.as_str(),
            _ => "",
        };
        let cleanup = disconnect_cleanup(&self.state, logging, call_id);
        let reservation = call.request.as_ref().and_then(stamped_reservation);
        let redactor = self.redactor.as_ref().map(Arc::clone);
        // the server layers ChatCalls' one counter onto every request
        let counter = call
            .request
            .as_ref()
            .and_then(|parts| parts.extensions.get::<Arc<Counter>>());
        let cost = cost_injection(&self.state, counter, self.ptu_cost_attribution);
        let generator =
            shared_stream_generator(&self.state, Arc::new(cleanup), reservation, redactor, cost)
                .await;
        generator.messages_stream(call, client_model)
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
