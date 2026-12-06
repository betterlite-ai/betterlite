use indexmap::{IndexMap, IndexSet};

use crate::adaptive_classification::request_type::RequestType;
use crate::feedback_math::{BanditDeltaValues, compute_bandit_delta};
use crate::feedback_signals::signal::{SignalDelta, merge_signal_deltas};
use crate::feedback_signals::turn::Turn;

use super::AdaptiveFeedback;
use super::error::FeedbackError;
use super::observation::SUCCESS_STATUS;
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
pub struct TurnRequest<'request> {
    pub session_id: &'request str,
    pub model_name: &'request str,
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

pub(super) fn record_turn(
    feedback: &mut AdaptiveFeedback,
    request: &TurnRequest<'_>,
) -> Result<RecordedCall, FeedbackError> {
    let mut state = turn::begin_turn(feedback, request);
    turn::apply_feedback(feedback, request, &mut state);
    turn::apply_response(feedback, request, &mut state)?;
    turn::advance_state(feedback, request, &state);
    let snapshots = snapshots_for(feedback, request.session_id, &state.persist_models);
    let (combined_delta, bandit_deltas) = collapse_deltas(state.bandit_deltas)?;
    Ok(RecordedCall {
        session_key: request.session_id.to_owned(),
        model_name: request.model_name.to_owned(),
        request_type: request.request_type,
        response_status: request.turn.response_status.unwrap_or(SUCCESS_STATUS),
        turn: RecordedTurn {
            combined_delta,
            bandit_deltas,
            snapshots,
        },
    })
}

fn snapshots_for(
    feedback: &AdaptiveFeedback,
    session_id: &str,
    models: &IndexSet<String>,
) -> Vec<PersistableSessionSnapshot> {
    let mut snapshots = Vec::with_capacity(models.len());
    for model in models {
        if let Some(state) = feedback.session_state(session_id, model) {
            snapshots.push(PersistableSessionSnapshot::from(state));
        }
    }
    snapshots
}

fn sweep_expired_contexts(feedback: &mut AdaptiveFeedback, now_millis: u64) {
    loop {
        let expired = feedback
            .feedback_contexts
            .first()
            .is_some_and(|(_session_id, context)| context.expires_at_millis <= now_millis);
        if !expired {
            break;
        }
        drop(feedback.feedback_contexts.shift_remove_index(0));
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
