use indexmap::{IndexMap, IndexSet};

use crate::adaptive_classification::request_type::RequestType;
use crate::feedback_math::{BanditDeltaValues, compute_bandit_delta};
use crate::feedback_signals::signal::{SignalDelta, merge_signal_deltas};
use crate::feedback_signals::turn::Turn;

use super::AdaptiveFeedback;
use super::error::FeedbackError;
use super::observation::{
    CallObservation, SUCCESS_STATUS, chosen_model, failure_status, last_user_content,
    recent_tool_results, resolve_session_key,
};
use super::snapshot::PersistableSessionSnapshot;

mod turn;

#[derive(Clone, Debug, PartialEq)]
pub struct BanditDelta {
    pub request_type: RequestType,
    pub model_name: String,
    pub values: BanditDeltaValues,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecordedTurn {
    pub combined_delta: SignalDelta,
    pub bandit_deltas: Vec<BanditDelta>,
    pub snapshots: Vec<PersistableSessionSnapshot>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecordedCall {
    pub session_key: String,
    pub model_name: String,
    pub request_type: RequestType,
    pub response_status: i64,
    pub turn: RecordedTurn,
}

#[derive(Clone, Debug)]
pub struct TurnRequest<'a> {
    pub session_id: &'a str,
    pub model_name: &'a str,
    pub request_type: RequestType,
    pub turn: Turn,
    pub now_millis: u64,
}

struct TurnState {
    previous: Option<(String, RequestType)>,
    effective_request_type: RequestType,
    feedback_delta: SignalDelta,
    response_delta: SignalDelta,
    next_turn_count: i64,
    clean_credit_awarded: bool,
    persist_models: IndexSet<String>,
    bandit_deltas: IndexMap<(RequestType, String), SignalDelta>,
}

impl AdaptiveFeedback {
    pub fn record_success(
        &mut self,
        observation: &CallObservation,
        now_millis: u64,
    ) -> Option<RecordedCall> {
        self.record(observation, SUCCESS_STATUS, now_millis)
    }

    pub fn record_failure(
        &mut self,
        observation: &CallObservation,
        now_millis: u64,
    ) -> Option<RecordedCall> {
        let status = failure_status(observation.response_status, observation.exception_status);
        self.record(observation, status, now_millis)
    }

    pub fn record_turn(&mut self, request: TurnRequest<'_>) -> Result<RecordedTurn, FeedbackError> {
        let mut state = self.begin_turn(&request);
        self.apply_feedback(&request, &mut state);
        self.apply_response(&request, &mut state)?;
        self.advance_state(&request, &state);
        let snapshots = self.snapshots_for(request.session_id, &state.persist_models);
        let (combined_delta, bandit_deltas) = collapse_deltas(state.bandit_deltas)?;
        Ok(RecordedTurn {
            combined_delta,
            bandit_deltas,
            snapshots,
        })
    }

    fn record(
        &mut self,
        observation: &CallObservation,
        response_status: i64,
        now_millis: u64,
    ) -> Option<RecordedCall> {
        let session_key = resolve_session_key(observation)?;
        let model_name = chosen_model(observation)?.to_owned();
        let user_content = last_user_content(&observation.messages);
        let request_type = self
            .classifier
            .classify_prompt(user_content.as_deref().unwrap_or_default());
        let (assistant_content, tool_calls) = match &observation.response {
            Some(response) => (response.content.clone(), response.tool_calls.clone()),
            None => (None, Vec::new()),
        };
        let turn = Turn {
            user_content,
            assistant_content,
            tool_calls,
            tool_results: recent_tool_results(&observation.messages),
            response_status: Some(response_status),
        };
        let request = TurnRequest {
            session_id: &session_key,
            model_name: &model_name,
            request_type,
            turn,
            now_millis,
        };
        match self.record_turn(request) {
            Ok(recorded) => Some(RecordedCall {
                session_key,
                model_name,
                request_type,
                response_status,
                turn: recorded,
            }),
            Err(error) => {
                tracing::warn!(
                    router = %self.router_name,
                    session_id = %session_key,
                    model = %model_name,
                    error = %error,
                    "adaptive feedback could not record the call; the response is unaffected"
                );
                None
            }
        }
    }

    fn snapshots_for(
        &self,
        session_id: &str,
        models: &IndexSet<String>,
    ) -> Vec<PersistableSessionSnapshot> {
        let mut snapshots = Vec::with_capacity(models.len());
        for model in models {
            if let Some(state) = self.session_state(session_id, model) {
                snapshots.push(PersistableSessionSnapshot::from(state));
            }
        }
        snapshots
    }

    fn sweep_expired_feedback_contexts(&mut self, now_millis: u64) {
        loop {
            let expired = self
                .feedback_contexts
                .first()
                .is_some_and(|(_session_id, context)| context.expires_at_millis <= now_millis);
            if !expired {
                break;
            }
            drop(self.feedback_contexts.shift_remove_index(0));
        }
    }
}

fn collapse_deltas(
    bandit_deltas: IndexMap<(RequestType, String), SignalDelta>,
) -> Result<(SignalDelta, Vec<BanditDelta>), FeedbackError> {
    let mut combined_delta = SignalDelta::default();
    let mut deltas = Vec::with_capacity(bandit_deltas.len());
    for ((delta_type, target_model), delta) in bandit_deltas {
        combined_delta = merge_signal_deltas(&[combined_delta, delta]);
        deltas.push(BanditDelta {
            request_type: delta_type,
            model_name: target_model,
            values: compute_bandit_delta(&delta)?,
        });
    }
    Ok((combined_delta, deltas))
}
