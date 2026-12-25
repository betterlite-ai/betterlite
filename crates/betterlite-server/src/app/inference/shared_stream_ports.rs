pub(crate) mod release;
mod tests;

use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use async_trait::async_trait;
use axum::http::request::Parts;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::Redactor;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_tokenizer::count::Counter;
use futures_util::stream::BoxStream;

use self::release::ProxyReservationRelease;
use super::chat_stream::logging::{ChatRequestLogging, LoggedRequest, disconnect_cleanup};
use super::chat_stream::parking::{StreamParking, stream_parking};
use super::stream_generator::hooks::ProxyStreamHooks;
use super::stream_generator::proxy_stream_hooks;
use crate::api::anthropic_messages_routes::state::{MessagesStreams, StreamLog};
use crate::pre_call::route_type::RouteType;
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::proxy_logging::deferred_stream::arming::StreamProducer;
use crate::shared_stream::call::{SharedCall, StreamAbort};
use crate::shared_stream::generator::{DEFAULT_LIMITS, SharedStreamGenerator};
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
    parking: Option<Arc<RequestParking>>,
) -> SharedStreamGenerator<UserAPIKeyAuth, ProxyStreamHooks> {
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
        // B8930's injector prices through B1717's stream recorder, which no production runtime builds yet (B8640)
        cost: None,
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
}

#[async_trait]
impl MessagesStreams for ProxyMessagesStreams {
    async fn serve(
        &self,
        call: SharedCall<UserAPIKeyAuth>,
        client_model: Option<&str>,
        log: Option<StreamLog>,
    ) -> BoxStream<'static, Result<Emitted, StreamAbort>> {
        let logged = match log {
            // the call holds a body stream that is not Sync, so the arming borrows only its parts
            Some(request) => {
                let parts = call.request.as_ref();
                self.armed(&call.request_data, &call.key, parts, request)
                    .await
            }
            None => None,
        };
        let parking = logged
            .as_ref()
            .and_then(|request| request.parking.as_ref().map(Arc::clone));
        // an unarmed stream keeps no logging object here, so every logging port answers as LiteLLM's None does
        let logging = Arc::new(ChatRequestLogging {
            logged,
            tracker: self.state.shared.http.tracker.clone(),
            now: SystemTime::now,
        });
        let call_id = match call.request_data.get(CALL_ID_KEY) {
            Some(Json::Text(id)) => id.as_str(),
            _ => "",
        };
        let cleanup = Arc::new(disconnect_cleanup(&self.state, logging, call_id));
        let reservation = call.request.as_ref().and_then(stamped_reservation);
        let redactor = self.redactor.as_ref().map(Arc::clone);
        let generator =
            shared_stream_generator(&self.state, cleanup, reservation, redactor, parking).await;
        generator.messages_stream(call, client_model)
    }
}

impl ProxyMessagesStreams {
    // _arm_deferred_stream_dispatch as the outcome arrives, native or bridged alike, before the generator takes a chunk
    async fn armed(
        &self,
        data: &JsonObject,
        key: &UserAPIKeyAuth,
        parts: Option<&Parts>,
        log: StreamLog,
    ) -> Option<LoggedRequest> {
        let runtime = self.state.shared.pass_through_logging.get()?;
        let counter = parts?.extensions.get::<Arc<Counter>>()?;
        let worker = Arc::clone(&runtime.worker);
        let success = Arc::clone(&log.exit.handler);
        let arming = stream_parking(StreamParking {
            server: &self.state,
            state: &log.state,
            data,
            counter,
            key,
            exit: log.exit,
            producer: StreamProducer::Native(worker),
            route_type: RouteType::AnthropicMessages,
        })
        .await;
        match arming {
            Ok(parking) => parking.map(|held| LoggedRequest {
                state: log.state,
                parking: Some(held),
                success,
            }),
            Err(error) => {
                tracing::error!(%error, "the /v1/messages stream logs at its end: its deferred log could not be armed");
                None
            }
        }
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
