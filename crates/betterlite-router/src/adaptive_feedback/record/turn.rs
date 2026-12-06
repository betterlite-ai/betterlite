use indexmap::{IndexMap, IndexSet};

use crate::adaptive_classification::constants::MIN_TURNS_FOR_CLEAN_CREDIT;
use crate::adaptive_classification::request_type::RequestType;
use crate::feedback_math::compute_bandit_delta;
use crate::feedback_signals::detector::{detect_response_signals, detect_user_feedback};
use crate::feedback_signals::signal::{SignalDelta, apply_signal_delta, merge_signal_deltas};
use crate::feedback_signals::state::advance_session_state;

use super::super::error::FeedbackError;
use super::super::{
    AdaptiveFeedback, FEEDBACK_CONTEXT_MAX_ENTRIES, FeedbackContext, OWNER_CACHE_TTL_MILLIS,
};
use super::{TurnRequest, TurnState, sweep_expired_contexts};

pub(super) fn begin_turn(feedback: &mut AdaptiveFeedback, request: &TurnRequest<'_>) -> TurnState {
    sweep_expired_contexts(feedback, request.now_millis);
    let earlier = feedback.feedback_contexts.shift_remove(request.session_id);
    let effective_request_type = if request.request_type == RequestType::General {
        earlier
            .as_ref()
            .map_or(request.request_type, |entry| entry.request_type)
    } else {
        request.request_type
    };
    feedback.get_or_create_session_state(
        request.session_id,
        request.model_name,
        effective_request_type,
        request.now_millis,
    );
    let (feedback_delta, response_delta) = detect_signals(feedback, request, earlier.as_ref());
    let mut persist_models = IndexSet::new();
    persist_models.insert(request.model_name.to_owned());
    let next_turn_count = earlier
        .as_ref()
        .map_or(1, |entry| entry.turn_count.saturating_add(1));
    let clean_credit_awarded = earlier
        .as_ref()
        .is_some_and(|entry| entry.clean_credit_awarded)
        || feedback_delta.satisfaction != 0;
    TurnState {
        previous: earlier.map(|entry| (entry.model_name, entry.request_type)),
        effective_request_type,
        feedback_delta,
        response_delta,
        next_turn_count,
        clean_credit_awarded,
        persist_models,
        bandit_deltas: IndexMap::new(),
    }
}

fn detect_signals(
    feedback: &AdaptiveFeedback,
    request: &TurnRequest<'_>,
    prior: Option<&FeedbackContext>,
) -> (SignalDelta, SignalDelta) {
    let tool_call_history = feedback
        .session_state(request.session_id, request.model_name)
        .map(|state| state.tool_call_history.clone())
        .unwrap_or_default();
    let allow_satisfaction = prior.is_some_and(|entry| {
        !entry.clean_credit_awarded
            && entry.turn_count.saturating_add(1) >= i64::from(MIN_TURNS_FOR_CLEAN_CREDIT)
    });
    let feedback_delta = detect_user_feedback(
        &feedback.detector,
        prior.and_then(|entry| entry.user_content.as_deref()),
        &request.turn,
        allow_satisfaction,
    );
    let response_delta = detect_response_signals(
        &feedback.detector,
        prior.and_then(|entry| entry.assistant_content.as_deref()),
        &tool_call_history,
        &request.turn,
    );
    (feedback_delta, response_delta)
}

pub(super) fn apply_feedback(
    feedback: &mut AdaptiveFeedback,
    request: &TurnRequest<'_>,
    state: &mut TurnState,
) {
    let Some((previous_model, previous_type)) = state.previous.clone() else {
        apply_initial_failure(feedback, request, state);
        return;
    };
    feedback.get_or_create_session_state(
        request.session_id,
        &previous_model,
        previous_type,
        request.now_millis,
    );
    if let Some(session_state) = feedback.session_state_mut(request.session_id, &previous_model) {
        apply_signal_delta(session_state, state.feedback_delta);
        if state.feedback_delta.satisfaction != 0 {
            session_state.clean_credit_awarded = true;
        }
    }
    state.persist_models.insert(previous_model.clone());
    if state.feedback_delta.any_fired() {
        feedback.feedback_attributed_total = feedback.feedback_attributed_total.saturating_add(1);
        if previous_model != request.model_name {
            feedback.cross_model_feedback_total =
                feedback.cross_model_feedback_total.saturating_add(1);
        }
    }
    state
        .bandit_deltas
        .insert((previous_type, previous_model), state.feedback_delta);
}

fn apply_initial_failure(
    feedback: &mut AdaptiveFeedback,
    request: &TurnRequest<'_>,
    state: &mut TurnState,
) {
    if state.feedback_delta.any_fired() {
        feedback.feedback_without_context_total =
            feedback.feedback_without_context_total.saturating_add(1);
    }
    let initial_failure = SignalDelta {
        misalignment: 0,
        stagnation: 0,
        disengagement: 0,
        satisfaction: 0,
        failure: state.feedback_delta.failure,
        r#loop: 0,
        exhaustion: 0,
    };
    if let Some(session_state) = feedback.session_state_mut(request.session_id, request.model_name)
    {
        apply_signal_delta(session_state, initial_failure);
    }
    state.bandit_deltas.insert(
        (state.effective_request_type, request.model_name.to_owned()),
        initial_failure,
    );
}

pub(super) fn apply_response(
    feedback: &mut AdaptiveFeedback,
    request: &TurnRequest<'_>,
    state: &mut TurnState,
) -> Result<(), FeedbackError> {
    if let Some(session_state) = feedback.session_state_mut(request.session_id, request.model_name)
    {
        apply_signal_delta(session_state, state.response_delta);
    }
    if !compute_bandit_delta(&state.response_delta)?.is_zero() {
        feedback.response_signal_updates_total =
            feedback.response_signal_updates_total.saturating_add(1);
    }
    let current_key = (state.effective_request_type, request.model_name.to_owned());
    let existing = state
        .bandit_deltas
        .get(&current_key)
        .copied()
        .unwrap_or_default();
    state.bandit_deltas.insert(
        current_key,
        merge_signal_deltas(&[existing, state.response_delta]),
    );
    Ok(())
}

pub(super) fn advance_state(
    feedback: &mut AdaptiveFeedback,
    request: &TurnRequest<'_>,
    state: &TurnState,
) {
    if let Some(session_state) = feedback.session_state_mut(request.session_id, request.model_name)
    {
        advance_session_state(session_state, &request.turn);
    }
    if feedback.feedback_contexts.len() >= FEEDBACK_CONTEXT_MAX_ENTRIES {
        drop(feedback.feedback_contexts.shift_remove_index(0));
    }
    feedback.feedback_contexts.insert(
        request.session_id.to_owned(),
        FeedbackContext {
            model_name: request.model_name.to_owned(),
            request_type: state.effective_request_type,
            user_content: request.turn.user_content.clone(),
            assistant_content: request.turn.assistant_content.clone(),
            turn_count: state.next_turn_count,
            clean_credit_awarded: state.clean_credit_awarded,
            expires_at_millis: request.now_millis.saturating_add(OWNER_CACHE_TTL_MILLIS),
        },
    );
}
