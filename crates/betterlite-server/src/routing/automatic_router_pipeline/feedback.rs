use std::sync::{Arc, PoisonError, Weak};

use async_trait::async_trait;
use betterlite_core::api::response_id_traversal::response_id::transcode;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::callback_logger::error::LoggerError;
use betterlite_logging::callback_logger::event::LoggerEvent;
use betterlite_logging::datadog_llm_obs::values::{as_object, as_text, mapping_field};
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

const NAME: &str = "AdaptiveRouterPostCallHook";

struct Feedback(Weak<ServerState>);

pub(in crate::routing) fn register(state: &Arc<ServerState>) {
    let identity = CallbackIdentity {
        class_name: NAME.to_owned(),
        attributes: IndexMap::new(),
    };
    let sink = CallbackSink::Logger(Arc::new(Feedback(Arc::downgrade(state))));
    let mut registry = state
        .shared
        .callbacks
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    let registration = registry.register(identity, sink, CallbackList::Callbacks);
    tracing::debug!(?registration, "adaptive feedback registration");
}

#[async_trait]
impl CallbackLogger for Feedback {
    fn callback_name(&self) -> &str {
        NAME
    }

    async fn async_log_success_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        self.observe(&event, SUCCESS_STATUS).await;
        Ok(())
    }

    async fn async_log_failure_event(&self, event: Arc<LoggerEvent>) -> Result<(), LoggerError> {
        let response =
            event
                .litellm_metadata
                .get("response_status")
                .and_then(|value| match value {
                    Json::Number(number) => number.as_i64(),
                    Json::Text(text) => text.parse().ok(),
                    Json::Null | Json::Bool(_) | Json::List(_) | Json::Object(_) => None,
                });
        let exception = event
            .payload
            .error_information
            .as_ref()
            .and_then(|error| error.error_code.as_ref()?.as_deref()?.parse().ok());
        self.observe(&event, failure_status(response, exception))
            .await;
        Ok(())
    }
}

impl Feedback {
    async fn observe(&self, event: &LoggerEvent, status: i64) {
        let Some(state) = self.0.upgrade() else {
            return;
        };
        let Some(live) = state.shared.strategies.get() else {
            return;
        };
        let Some((entry, binding)) = selected(live, event) else {
            return;
        };
        let now = u64::try_from(state.virtual_key_auth.clock.now().timestamp_millis())
            .unwrap_or_default();
        let observation = observed_call(event, status);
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
    event: &LoggerEvent,
) -> Option<(Arc<AdaptiveEntry>, AdaptiveObservations)> {
    let metadata = &event.litellm_metadata;
    let choice = metadata.get(CHOSEN_MODEL_KEY).and_then(as_text)?;
    let decision = mapping_field(metadata, "routing_decision").or_else(|| {
        event
            .payload
            .metadata
            .routing_decision
            .as_ref()
            .and_then(as_object)
    })?;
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

fn observed_call(event: &LoggerEvent, status: i64) -> CallObservation {
    let payload = &event.payload;
    let mut params = JsonMap::from([(
        "metadata".to_owned(),
        Json::Object((*event.litellm_metadata).clone()),
    )]);
    if !payload.session_id.is_empty() {
        params.insert(
            "litellm_session_id".to_owned(),
            Json::Text(payload.session_id.clone()),
        );
    }
    let mut messages = Vec::new();
    if let Some(Json::List(rows)) = &payload.messages {
        messages.extend(
            rows.iter()
                .filter_map(as_object)
                .map(|row| ObservedMessage {
                    role: row.get("role").and_then(as_text).map(str::to_owned),
                    content: row.get("content").cloned(),
                    is_error: row.get("is_error") == Some(&Json::Bool(true)),
                }),
        );
    }
    CallObservation {
        litellm_params: Some(Json::Object(params)),
        messages,
        response: payload.response.as_ref().and_then(assistant),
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
    let Some(service) = &binding.service else {
        return;
    };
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
