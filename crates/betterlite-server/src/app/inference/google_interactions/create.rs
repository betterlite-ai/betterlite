use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::interactions::create::{
    AsyncAnswer, CreateAnswer, acreate,
    request::{
        AsyncInteractionCreateDeps, InteractionCreateRequest, InteractionEndpoint, PollingDeps,
    },
};
use betterlite_core::api::interactions::streaming::call_logging::StreamHandles;
use betterlite_http::interactions::base::Logging;
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_logging::logging_interactions::completion::InteractionLoggingState;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_openai::openai_base_config::Object;
use jiff::tz::TimeZone;

use super::calls::InteractionCalls;
use super::lend::{Lend, give_back};
use crate::api::interaction_routes::{
    calls::{Configs, Failure, decode},
    create::Creation,
    polls::Registry,
    reply::Answer,
};
use crate::api::responses_routes::provider::bridge::ResponsesBridge;

// A during-call rejection drops the pending create before the failure hook reads the slot.
struct Handoff<'slot> {
    slot: Option<&'slot Mutex<LoggingState>>,
    pending: &'slot Mutex<Option<InteractionLoggingState>>,
}

impl<'slot> Handoff<'slot> {
    fn new(lend: Lend<'slot>, handles: &'slot StreamHandles) -> Self {
        let (logging, slot) = lend.lent();
        let pending = &handles.state;
        let state = InteractionLoggingState {
            logging,
            correlation: CorrelationContext::default(),
        };
        *pending.lock().unwrap_or_else(PoisonError::into_inner) = Some(state);
        Self { slot, pending }
    }
}

impl Drop for Handoff<'_> {
    fn drop(&mut self) {
        if self.slot.is_some()
            && let Some(state) = self
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
        {
            give_back(self.slot, state.logging);
        }
    }
}

type Created = (AsyncAnswer<Configs, ResponsesBridge>, Registry);

async fn attempt(
    calls: &InteractionCalls,
    (handles, lend): (StreamHandles, Lend<'_>),
    configs: &Configs,
    bridge: &ResponsesBridge,
    (request, endpoint, settings): (
        &InteractionCreateRequest<'_>,
        &InteractionEndpoint,
        PollSettings,
    ),
) -> Result<Created, Failure> {
    let mut registry = Registry::default();
    let snapshot = calls.resources.google.tables.model_cost.load();
    let deps = AsyncInteractionCreateDeps {
        clients: &mut calls.resources.clients(),
        http: &mut Logging::default(),
        logging: &handles.state,
        callbacks: &handles.callbacks,
        release: calls.release.clone(),
        redactor: &calls.resources.server.executor.redactor,
        resolution: &calls.resources.google.tables.context(&snapshot),
        endpoint,
        now: &SystemTime::now,
        ids: &UuidV4,
        zone: &TimeZone::UTC,
        limits: bridge.limits,
        polling: PollingDeps {
            registry: &mut registry,
            fetch: calls.resources.fetch(configs),
            settings,
        },
    };
    let mut handoff = Handoff::new(lend, &handles);
    let answer = Box::pin(acreate(deps, configs, bridge, (), request)).await?;
    handoff.slot = None;
    Ok((answer, registry))
}

pub(super) async fn create(
    calls: &InteractionCalls,
    data: Object,
    handover: (StreamHandles, Lend<'_>),
    configs: &Configs,
    caller: Option<Arc<UserAPIKeyAuth>>,
) -> Result<Answer, Failure> {
    let mut fields: Creation = decode(data)?;
    let endpoint = fields.endpoint();
    let settings = calls.resources.polling.clone()?;
    let server = &calls.resources.server;
    let request = fields.request(server.config.sections.routing_timeouts.global)?;
    let bridge = ResponsesBridge {
        state: Arc::clone(server),
        limits: ApiLimits::default(),
        rows: Arc::clone(&calls.rows),
        caller,
        callbacks: Arc::clone(&calls.resources.callbacks),
        failure: Arc::clone(&calls.failure),
    };
    let inputs = (&request, &endpoint, settings);
    let (answer, registry) = attempt(calls, handover, configs, &bridge, inputs).await?;
    match answer {
        CreateAnswer::Complete(response) => {
            if let Some(id) = &response.id {
                calls.resources.track(id, registry);
            }
            Answer::json(response.as_ref(), &response.hidden_params)
        }
        CreateAnswer::Native(stream) => Answer::native(stream),
        CreateAnswer::Bridge(events) => Ok(Answer::bridged(events)),
    }
}
