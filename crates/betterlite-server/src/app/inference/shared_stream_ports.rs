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
use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_redact::secret::Redactor;
use betterlite_server_base::middleware::budget_release::slot::ReservationSlot;
use betterlite_tokenizer::count::Counter;
use futures_util::StreamExt as _;
use futures_util::stream::BoxStream;
use opentelemetry::Context;
use opentelemetry::context::FutureExt as _;
use tokio::sync::OnceCell;

use self::cost::cost_injection;
use self::release::ProxyReservationRelease;
use super::chat_stream::logging::{ChatRequestLogging, disconnect_cleanup};
use super::stream_generator::hooks::ProxyStreamHooks;
use super::stream_generator::native::{ArmedStream, NativeLog};
use super::stream_generator::proxy_stream_hooks;
use crate::api::anthropic_messages_routes::state::MessagesStreams;
use crate::app::agents::a2a::events::check_history;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::proxy_logging::deferred_stream::RequestParking;
use crate::proxy_logging::state::{callbacks, listed_callbacks};
use crate::shared_stream::call::{SharedCall, StreamAbort};
use crate::shared_stream::generator::{DEFAULT_LIMITS, SharedStreamGenerator};
use crate::shared_stream::ports::{CostInjection, ReservationRelease};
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

// A2A shares one generator across requests, so it resolves hooks and cleanup at stream time.
#[must_use]
pub(crate) fn route_stream_generator(
    state: &Arc<ServerState>,
    counter: &Arc<Counter>,
) -> SharedStreamGenerator<UserAPIKeyAuth, PerStreamHooks> {
    let hooks = Arc::new(PerStreamHooks {
        state: Arc::clone(state),
        counter: Arc::clone(counter),
        injection: OnceCell::new(),
    });
    let cost = state
        .config
        .sections
        .stream_usage_cost
        .enabled
        .then(|| -> Arc<dyn CostInjection> { Arc::<PerStreamHooks>::clone(&hooks) });
    SharedStreamGenerator {
        hooks: Arc::clone(&hooks),
        cleanup: Arc::<PerStreamHooks>::clone(&hooks),
        reservation: hooks,
        cost,
        redactor: Some(Arc::clone(&state.redactor)),
        limits: DEFAULT_LIMITS,
        // The A2A relay owns its keepalive frames.
        anthropic_ping: None,
    }
}

pub(crate) struct PerStreamHooks {
    state: Arc<ServerState>,
    counter: Arc<Counter>,
    pub(crate) injection: OnceCell<Option<Arc<dyn CostInjection>>>,
}

pub(crate) async fn stream_ptu(state: &ServerState) -> bool {
    matches!(
        state
            .shared
            .live_secrets
            .secret_bool(PTU_COST_ATTRIBUTION_ENV_VAR)
            .await,
        Ok(Some(true))
    )
}

impl PerStreamHooks {
    // The mount is synchronous. Resolve the injector before the first generator poll.
    pub(crate) async fn prepare(&self) {
        let _listed = callbacks::callbacks(&self.state.shared.proxy_logging).await;
        if self.state.config.sections.stream_usage_cost.enabled {
            self.injection
                .get_or_init(|| async {
                    let ptu = stream_ptu(&self.state).await;
                    cost_injection(&self.state, Some(&self.counter), ptu)
                })
                .await;
        }
    }

    fn capabilities(&self) -> Arc<CallbackCapabilities> {
        let logging = &self.state.shared.proxy_logging;
        logging
            .core
            .capability_cache
            .capabilities(&listed_callbacks(logging))
    }
}

impl CostInjection for PerStreamHooks {
    fn inject(&self, item: StreamItem, model_name: &str) -> StreamItem {
        match self.injection.get() {
            Some(Some(injector)) => injector.inject(item, model_name),
            None | Some(None) => item,
        }
    }
}

impl ReservationRelease<UserAPIKeyAuth> for PerStreamHooks {
    // The body owns the request's ProxyReservationRelease, including the interval before the generator starts.
    fn release_on_cancel(&self, _key: &UserAPIKeyAuth) {}
}

#[async_trait]
impl StreamHooks<UserAPIKeyAuth> for PerStreamHooks {
    fn needs_iterator_wrap(&self) -> bool {
        self.capabilities().streaming.has_iterator_override
    }

    fn needs_per_chunk_hook(&self) -> bool {
        self.capabilities().needs_per_chunk_hook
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
        let edited = hooks
            .chunk_hook(item, key, request_data, str_so_far)
            .await?;
        check_history(&edited, str_so_far.unwrap_or_default().len())?;
        Ok(edited)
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

impl StreamCleanup<UserAPIKeyAuth> for PerStreamHooks {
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
        mut call: SharedCall<UserAPIKeyAuth>,
        client_model: Option<&str>,
    ) -> BoxStream<'static, Result<Emitted, StreamAbort>> {
        let reservation = call.request.as_ref().and_then(stamped_reservation);
        let log = call
            .request
            .as_mut()
            .and_then(|parts| parts.extensions.remove::<NativeLog>());
        let counter = call
            .request
            .as_ref()
            .and_then(|parts| parts.extensions.get::<Arc<Counter>>());
        let cost = cost_injection(&self.state, counter, self.ptu_cost_attribution);
        let armed = match log {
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
                let fallback: Arc<dyn StreamCleanup<UserAPIKeyAuth>> =
                    Arc::new(call_cleanup(&self.state, &call.request_data));
                (fallback, None)
            }
        };
        let generator = shared_stream_generator(self, cleanup, reservation, parking, cost).await;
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
