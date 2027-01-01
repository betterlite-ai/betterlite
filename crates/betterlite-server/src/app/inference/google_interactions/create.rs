use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use betterlite_anthropic::stream_state::state::UuidV4;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::env_integer::timeout::RequestTimeout;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::interactions::create::{
    AsyncAnswer, CreateAnswer, acreate,
    request::{
        AsyncInteractionCreateDeps, InteractionCreateRequest, InteractionEndpoint,
        InteractionEnvironment, PollingDeps,
    },
};
use betterlite_core::api::interactions::streaming::call_logging::StreamHandles;
use betterlite_http::interactions::base::{Logging, Params};
use betterlite_interactions::poll_settings::PollSettings;
use betterlite_interactions::types::interaction::InteractionInput;
use betterlite_interactions::types::json::Object as InteractionObject;
use betterlite_interactions::types::tools::Tool;
use betterlite_logging::logging_interactions::completion::InteractionLoggingState;
use betterlite_logging::logging_interactions::reservation::ReservationRelease;
use betterlite_logging::logging_state::LoggingState;
use betterlite_logging::logging_state::correlation::CorrelationContext;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::openai_base_config::Object;
use jiff::tz::TimeZone;
use secrecy::SecretString;
use serde::Deserialize;

use super::calls::{Configs, Failure, InteractionCalls, decode};
use super::lend::{Lend, give_back};
use super::polls::Registry;
use super::stream::Answer;
use crate::api::responses_routes::provider::bridge::ResponsesBridge;

#[derive(Deserialize)]
struct Creation {
    model: Option<String>,
    agent: Option<String>,
    input: Option<InteractionInput>,
    tools: Option<Vec<Tool>>,
    system_instruction: Option<String>,
    generation_config: Option<InteractionObject>,
    stream: Option<bool>,
    store: Option<bool>,
    background: Option<bool>,
    environment: Option<InteractionEnvironment>,
    response_modalities: Option<Vec<String>>,
    response_format: Option<InteractionObject>,
    response_mime_type: Option<String>,
    previous_interaction_id: Option<String>,
    extra_headers: Option<BTreeMap<String, String>>,
    extra_body: Option<Params>,
    timeout: Option<f64>,
    custom_llm_provider: Option<String>,
    api_key: Option<SecretString>,
    api_base: Option<String>,
    #[serde(flatten)]
    kwargs: JsonObject,
}

impl Creation {
    fn request(
        &mut self,
        request_timeout: RequestTimeout,
    ) -> Result<InteractionCreateRequest<'_>, Failure> {
        let timeout = self.timeout.map(Duration::try_from_secs_f64).transpose()?;
        Ok(InteractionCreateRequest {
            model: self.model.as_deref(),
            agent: self.agent.as_deref(),
            input: self.input.as_ref(),
            tools: self.tools.as_deref(),
            system_instruction: self.system_instruction.as_deref(),
            generation_config: self.generation_config.as_ref(),
            stream: self.stream,
            store: self.store,
            background: self.background,
            environment: self.environment.as_ref(),
            response_modalities: self.response_modalities.as_deref(),
            response_format: self.response_format.as_ref(),
            response_mime_type: self.response_mime_type.as_deref(),
            previous_interaction_id: self.previous_interaction_id.as_deref(),
            extra_headers: self.extra_headers.take().unwrap_or_default(),
            extra_body: self.extra_body.as_ref(),
            timeout,
            request_timeout,
            custom_llm_provider: self.custom_llm_provider.as_deref(),
            kwargs: &self.kwargs,
        })
    }
}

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

type Created<Release> = (AsyncAnswer<Configs, ResponsesBridge>, Registry<Release>);

async fn attempt<Release>(
    calls: &InteractionCalls<Release>,
    (handles, lend): (StreamHandles, Lend<'_>),
    configs: &Configs,
    bridge: &ResponsesBridge,
    (request, endpoint, settings): (
        &InteractionCreateRequest<'_>,
        &InteractionEndpoint,
        PollSettings,
    ),
) -> Result<Created<Release>, Failure>
where
    Release: ReservationRelease + Clone + 'static,
{
    let mut registry = Registry::default();
    let snapshot = calls.google.tables.model_cost.load();
    let deps = AsyncInteractionCreateDeps {
        clients: &mut calls.clients(),
        http: &mut Logging::default(),
        logging: &handles.state,
        callbacks: &handles.callbacks,
        release: calls.release.clone(),
        redactor: &calls.state.executor.redactor,
        resolution: &calls.google.tables.context(&snapshot),
        endpoint,
        now: &SystemTime::now,
        ids: &UuidV4,
        zone: &TimeZone::UTC,
        limits: ApiLimits::default(),
        polling: PollingDeps {
            registry: &mut registry,
            fetch: calls.fetch(configs),
            settings,
        },
    };
    let mut handoff = Handoff::new(lend, &handles);
    let answer = Box::pin(acreate(deps, configs, bridge, (), request)).await?;
    handoff.slot = None;
    Ok((answer, registry))
}

pub(super) async fn create<Release>(
    calls: &InteractionCalls<Release>,
    data: Object,
    handover: (StreamHandles, Lend<'_>),
    configs: &Configs,
    caller: Option<Arc<UserAPIKeyAuth>>,
) -> Result<Answer, Failure>
where
    Release: ReservationRelease + Clone + 'static,
{
    let mut fields: Creation = decode(data)?;
    let endpoint = InteractionEndpoint {
        api_base: fields.api_base.take(),
        api_key: fields.api_key.take(),
    };
    let settings = calls.polling.clone()?;
    let request = fields.request(calls.state.config.sections.routing_timeouts.global)?;
    let bridge = ResponsesBridge {
        state: Arc::clone(&calls.state),
        rows: Arc::clone(&calls.rows),
        caller,
        callbacks: Arc::clone(&calls.callbacks),
        failure: Arc::clone(&calls.failure),
    };
    let inputs = (&request, &endpoint, settings);
    let (answer, registry) = attempt(calls, handover, configs, &bridge, inputs).await?;
    match answer {
        CreateAnswer::Complete(response) => {
            if let Some(id) = &response.id {
                calls.track(id, registry);
            }
            Answer::json(response.as_ref(), &response.hidden_params)
        }
        CreateAnswer::Native(stream) => Answer::native(stream),
        CreateAnswer::Bridge(events) => Ok(Answer::bridged(events)),
    }
}
