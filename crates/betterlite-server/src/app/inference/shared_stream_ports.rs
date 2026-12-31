mod cost;
pub(crate) mod release;
mod tests;

use std::sync::{Arc, PoisonError};
use std::time::SystemTime;

use async_stream::stream;
use async_trait::async_trait;
use axum::http::request::Parts;
use betterlite_auth::reservation_settlement::handle::ReservationHandle;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::ptu_pricing::load_ptu_cost_flag;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::Redactor;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_tokenizer::count::Counter;
use futures_util::StreamExt as _;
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
use crate::sse_data_generator::types::{
    CleanupOutcome, ItemStream, StreamCleanup, StreamFailure, StreamHooks,
};
use crate::state::ServerState;
use crate::stream_chunks::StreamItem;
use crate::stream_cleanup::cleanup::DisconnectCleanup;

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
    proxy_generator(state, hooks, cleanup, reservation, redactor, cost)
}

// The same generator for a route whose state holds one generator for every stream, so the hooks and the cleanup are made per stream
#[must_use]
pub(crate) fn route_stream_generator(
    state: &Arc<ServerState>,
    counter: &Arc<Counter>,
) -> SharedStreamGenerator<UserAPIKeyAuth, PerStreamHooks> {
    let hooks = PerStreamHooks {
        state: Arc::clone(state),
    };
    let cleanup = Arc::new(PerStreamCleanup {
        state: Arc::clone(state),
    });
    // read once here, since a secret manager read blocks
    let ptu = load_ptu_cost_flag(&state.shared.secrets, &state.shared.environment);
    let cost = cost_injection(state, Some(counter), ptu);
    // the edge layer owns the slot and takes it when the handler returns, before the body streams
    let redactor = Some(Arc::clone(&state.redactor));
    proxy_generator(state, hooks, cleanup, None, redactor, cost)
}

fn proxy_generator<H>(
    state: &ServerState,
    hooks: H,
    cleanup: Arc<dyn StreamCleanup<UserAPIKeyAuth>>,
    reservation: Option<ReservationHandle>,
    redactor: Option<Arc<Redactor>>,
    cost: Option<Arc<dyn CostInjection>>,
) -> SharedStreamGenerator<UserAPIKeyAuth, H> {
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

// B8632's hooks over the callbacks listed when each hook runs, since one generator serves every stream of the route
pub(crate) struct PerStreamHooks {
    pub(crate) state: Arc<ServerState>,
}

#[async_trait]
impl StreamHooks<UserAPIKeyAuth> for PerStreamHooks {
    // the callbacks are only read inside the hooks, so the generator offers every stream to the wrapper
    fn needs_iterator_wrap(&self) -> bool {
        true
    }

    // and every chunk to the chunk hook, which passes a chunk through when no callback edits it
    fn needs_per_chunk_hook(&self) -> bool {
        true
    }

    fn wrap_iterator(
        &self,
        items: ItemStream,
        key: &UserAPIKeyAuth,
        request_data: &JsonObject,
    ) -> ItemStream {
        let state = Arc::clone(&self.state);
        let caller = key.clone();
        let data = request_data.clone();
        stream! {
            let hooks = proxy_stream_hooks(&state, None).await;
            let mut wrapped = hooks.wrap_iterator(items, &caller, &data);
            while let Some(item) = wrapped.next().await {
                yield item;
            }
        }
        .boxed()
    }

    async fn chunk_hook(
        &self,
        item: StreamItem,
        key: &UserAPIKeyAuth,
        request_data: &JsonObject,
        str_so_far: Option<&str>,
    ) -> Result<StreamItem, StreamFailure> {
        let hooks = proxy_stream_hooks(&self.state, None).await;
        hooks.chunk_hook(item, key, request_data, str_so_far).await
    }

    async fn failure_hook(
        &self,
        key: &UserAPIKeyAuth,
        failure: &StreamFailure,
        request_data: &JsonObject,
    ) -> Result<(), StreamFailure> {
        let hooks = proxy_stream_hooks(&self.state, None).await;
        hooks.failure_hook(key, failure, request_data).await
    }

    // these streams park no logging, so there is nothing to fire
    fn fire_deferred_stream_logging(&self, _request_data: &JsonObject) {}
}

// B8633's cleanup for the call the ending stream's request data names
pub(crate) struct PerStreamCleanup {
    pub(crate) state: Arc<ServerState>,
}

impl StreamCleanup<UserAPIKeyAuth> for PerStreamCleanup {
    fn finalize(&self, outcome: CleanupOutcome<UserAPIKeyAuth>) {
        call_cleanup(&self.state, &outcome.request_data).finalize(outcome);
    }
}

// the route keeps no logging object for its stream, so every logging port answers as LiteLLM's None does
fn call_cleanup(
    state: &ServerState,
    request_data: &JsonObject,
) -> DisconnectCleanup<UserAPIKeyAuth> {
    let logging = Arc::new(ChatRequestLogging {
        logged: None,
        tracker: state.shared.http.tracker.clone(),
        now: SystemTime::now,
    });
    let call_id = match request_data.get(CALL_ID_KEY) {
        Some(Json::Text(id)) => id.as_str(),
        _ => "",
    };
    disconnect_cleanup(state, logging, call_id)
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
        let cleanup = call_cleanup(&self.state, &call.request_data);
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
