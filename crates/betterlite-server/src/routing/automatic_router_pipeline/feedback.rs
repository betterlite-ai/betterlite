use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::{LoggerEvent, SuccessCall};
use betterlite_logging::datadog_llm_obs::values::{as_object, as_text, mapping_field};
use betterlite_logging::logging_failure::deployment::{
    DeploymentFailureEvent, DeploymentFailureListener,
};
use betterlite_logging::registry::identity::CallbackIdentity;
use betterlite_logging::registry::phases::CallbackList;
use betterlite_logging::registry::sink::CallbackSink;
use betterlite_models::decisions::Json;
use betterlite_router::adaptive_classification::constants::CHOSEN_MODEL_KEY;
use betterlite_router::adaptive_feedback::observation::{
    AssistantObservation, CallObservation, ObservedMessage, SUCCESS_STATUS, failure_status,
};
use betterlite_router::adaptive_feedback::record::{BanditDelta, RecordedTurn};
use betterlite_router::bandit_math::{BanditCell, apply_delta};
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::strategy_registration::registry::{AdaptiveEntry, StrategyKey};
use betterlite_router::tag_routing::request::CONSUMED_REQUEST_TAGS_KEY;
use indexmap::IndexMap;

use crate::routing::strategy_registration::{AdaptiveObservations, LiveStrategies};
use crate::state::ServerState;
use crate::state::shared::StrategiesSlot;

const NAME: &str = "AdaptiveRouterPostCallHook";

pub(crate) struct Feedback(pub StrategiesSlot);

pub(in crate::routing) fn register(state: &ServerState) {
    let identity = CallbackIdentity {
        class_name: NAME.to_owned(),
        attributes: IndexMap::new(),
    };
    let sink = CallbackSink::Logger(Arc::new(Feedback(Arc::clone(&state.shared.strategies))));
    let mut registry = state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let registration = registry.register(identity, sink, CallbackList::Success);
    tracing::debug!(?registration, "adaptive feedback registration");
}

#[async_trait]
impl CallbackLogger for Feedback {
    fn callback_name(&self) -> &str {
        NAME
    }

    fn reads_call_details(&self) -> bool {
        true
    }

    async fn async_log_success_call(
        &self,
        event: Arc<LoggerEvent>,
        call: Arc<SuccessCall>,
    ) -> Result<(), LoggerError> {
        if let Some(params) = mapping_field(&call.call_details, "litellm_params") {
            let rows = if let Some(Json::List(messages)) = &event.payload.messages {
                messages.as_slice()
            } else {
                &[]
            };
            let response = event.payload.response.as_ref().and_then(assistant);
            self.observe(params, rows, response, SUCCESS_STATUS).await;
        }
        Ok(())
    }
}

#[async_trait]
impl DeploymentFailureListener for Feedback {
    async fn deployment_failed(&self, event: &DeploymentFailureEvent<'_>) {
        let response = event
            .state
            .httpx_response
            .as_ref()
            .map(|http| http.status)
            .or(event.exception.response_status_code);
        let status = failure_status(
            response.map(i64::from),
            event.exception.status_code.map(i64::from),
        );
        let messages = event.state.messages.as_deref().unwrap_or_default();
        self.observe(&event.state.litellm_params, messages, None, status)
            .await;
    }
}

impl Feedback {
    async fn observe(
        &self,
        params: &JsonMap,
        rows: &[Json],
        response: Option<AssistantObservation>,
        status: i64,
    ) {
        let Some(live) = self.0.get() else {
            return;
        };
        let Some((entry, binding)) = selected(live, params) else {
            return;
        };
        let Some(state) = live.state.upgrade() else {
            return;
        };
        let now = u64::try_from(state.virtual_key_auth.clock.now().timestamp_millis())
            .unwrap_or_default();
        let observation = observed_call(params, rows, response, status);
        let turn = {
            let mut feedback = binding
                .feedback
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let Some(call) = feedback.record(&observation, status, now) else {
                return;
            };
            update_cells(&entry, &call.turn.bandit_deltas);
            call.turn
        };
        persist(&binding, turn).await;
    }
}

// Use the logical pick and the selected marker's tags, never the upstream model ID.
fn selected(
    live: &LiveStrategies,
    params: &JsonMap,
) -> Option<(Arc<AdaptiveEntry>, AdaptiveObservations)> {
    let fields = mapping_field(params, "metadata")?;
    let choice = fields.get(CHOSEN_MODEL_KEY).and_then(as_text)?;
    let metadata = mapping_field(params, "litellm_metadata").unwrap_or(fields);
    let decision = mapping_field(metadata, "routing_decision")?;
    if as_text(decision.get("routed_model")?)? != choice {
        return None;
    }
    let name = as_text(decision.get("router_model_name")?)?;
    let published = live.registration.published.load();
    let entries = published.adaptive.entries.get(name)?;
    let entry = if let Some(stamp) = mapping_field(metadata, CONSUMED_REQUEST_TAGS_KEY) {
        let tags: Vec<String> = transcode(stamp.get("tags")?).ok()?;
        entries.iter().find(|row| row.tags == tags)?
    } else {
        entries
            .iter()
            .find(|row| row.tags.iter().any(|tag| tag == "default"))
            .or_else(|| entries.first())?
    };
    let key = StrategyKey {
        model_name: name.to_owned(),
        tags: entry.tags.clone(),
    };
    Some((
        Arc::clone(&entry.strategy),
        live.observations(&key, &entry.strategy)?,
    ))
}

fn observed_call(
    params: &JsonMap,
    rows: &[Json],
    response: Option<AssistantObservation>,
    status: i64,
) -> CallObservation {
    let messages = rows
        .iter()
        .filter_map(as_object)
        .map(|row| ObservedMessage {
            role: row.get("role").and_then(as_text).map(str::to_owned),
            content: row.get("content").cloned(),
            is_error: row.get("is_error") == Some(&Json::Bool(true)),
        })
        .collect();
    let identity = params
        .iter()
        .filter(|(key, _)| matches!(key.as_str(), "litellm_session_id" | "metadata"))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    CallObservation {
        litellm_params: Some(Json::Object(identity)),
        messages,
        response,
        response_status: Some(status),
        exception_status: None,
    }
}

fn assistant(response: &Json) -> Option<AssistantObservation> {
    let Json::List(choices) = as_object(response)?.get("choices")? else {
        return None;
    };
    let message = mapping_field(as_object(choices.first()?)?, "message")?;
    Some(AssistantObservation {
        content: message.get("content").and_then(as_text).map(str::to_owned),
        tool_calls: message
            .get("tool_calls")
            .and_then(|tools| transcode(tools).ok())
            .unwrap_or_default(),
    })
}

fn update_cells(entry: &AdaptiveEntry, deltas: &[BanditDelta]) {
    let Some(mut snapshot) = entry.snapshot() else {
        return;
    };
    for delta in deltas {
        let Some(cell) = snapshot
            .cells
            .iter_mut()
            .find(|cell| cell.request_type == delta.request_type && cell.model == delta.model_name)
        else {
            continue;
        };
        let prior = BanditCell {
            alpha: cell.alpha,
            beta: cell.beta,
        };
        if let Ok(updated) = apply_delta(prior, delta.values.alpha, delta.values.beta) {
            cell.alpha = updated.alpha;
            cell.beta = updated.beta;
        }
    }
    entry.adopt_cells(&snapshot.cells);
}

async fn persist(binding: &AdaptiveObservations, turn: RecordedTurn) {
    let service = &binding.service;
    for delta in turn.bandit_deltas {
        if delta.values.is_zero() {
            continue;
        }
        let result = service
            .add_state_delta(
                delta.request_type,
                &delta.model_name,
                delta.values.alpha,
                delta.values.beta,
            )
            .await;
        if let Err(error) = result {
            tracing::warn!(%error, "could not queue adaptive state");
        }
    }
    for snapshot in turn.snapshots {
        service.add_session_state(snapshot).await;
    }
}
