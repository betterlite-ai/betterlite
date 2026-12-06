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
use super::{TurnRequest, TurnState};

impl AdaptiveFeedback {
    pub(super) fn begin_turn(&mut self, request: &TurnRequest<'_>) -> TurnState {
        self.sweep_expired_contexts(request.now_millis);
        let previous = self.feedback_contexts.shift_remove(request.session_id);
        let effective_request_type = if request.request_type == RequestType::General {
            previous
                .as_ref()
                .map_or(request.request_type, |previous| previous.request_type)
        } else {
            request.request_type
        };
        self.get_or_create_session_state(
            request.session_id,
            request.model_name,
            effective_request_type,
            request.now_millis,
        );
        let (feedback_delta, response_delta) = self.detect_signals(request, previous.as_ref());
        let mut persist_models = IndexSet::new();
        persist_models.insert(request.model_name.to_owned());
        let next_turn_count = previous
            .as_ref()
            .map_or(1, |previous| previous.turn_count.saturating_add(1));
        let clean_credit_awarded = previous
            .as_ref()
            .is_some_and(|previous| previous.clean_credit_awarded)
            || feedback_delta.satisfaction != 0;
        TurnState {
            previous: previous.map(|previous| (previous.model_name, previous.request_type)),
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
        &self,
        request: &TurnRequest<'_>,
        previous: Option<&FeedbackContext>,
    ) -> (SignalDelta, SignalDelta) {
        let tool_call_history = self
            .session_state(request.session_id, request.model_name)
            .map(|state| state.tool_call_history.clone())
            .unwrap_or_default();
        let allow_satisfaction = previous.is_some_and(|previous| {
            !previous.clean_credit_awarded
                && previous.turn_count.saturating_add(1) >= i64::from(MIN_TURNS_FOR_CLEAN_CREDIT)
        });
        let feedback_delta = detect_user_feedback(
            &self.detector,
            previous.and_then(|previous| previous.user_content.as_deref()),
            &request.turn,
            allow_satisfaction,
        );
        let response_delta = detect_response_signals(
            &self.detector,
            previous.and_then(|previous| previous.assistant_content.as_deref()),
            &tool_call_history,
            &request.turn,
        );
        (feedback_delta, response_delta)
    }

    pub(super) fn apply_feedback(&mut self, request: &TurnRequest<'_>, state: &mut TurnState) {
        let Some((previous_model, previous_type)) = state.previous.clone() else {
            self.apply_initial_failure(request, state);
            return;
        };
        self.get_or_create_session_state(
            request.session_id,
            &previous_model,
            previous_type,
            request.now_millis,
        );
        if let Some(session_state) = self.session_state_mut(request.session_id, &previous_model) {
            apply_signal_delta(session_state, state.feedback_delta);
            if state.feedback_delta.satisfaction != 0 {
                session_state.clean_credit_awarded = true;
            }
        }
        state.persist_models.insert(previous_model.clone());
        if state.feedback_delta.any_fired() {
            self.feedback_attributed_total = self.feedback_attributed_total.saturating_add(1);
            if previous_model != request.model_name {
                self.cross_model_feedback_total = self.cross_model_feedback_total.saturating_add(1);
            }
        }
        state
            .bandit_deltas
            .insert((previous_type, previous_model), state.feedback_delta);
    }

    fn apply_initial_failure(&mut self, request: &TurnRequest<'_>, state: &mut TurnState) {
        if state.feedback_delta.any_fired() {
            self.feedback_without_context_total =
                self.feedback_without_context_total.saturating_add(1);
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
        if let Some(session_state) = self.session_state_mut(request.session_id, request.model_name)
        {
            apply_signal_delta(session_state, initial_failure);
        }
        state.bandit_deltas.insert(
            (state.effective_request_type, request.model_name.to_owned()),
            initial_failure,
        );
    }

    pub(super) fn apply_response(
        &mut self,
        request: &TurnRequest<'_>,
        state: &mut TurnState,
    ) -> Result<(), FeedbackError> {
        if let Some(session_state) = self.session_state_mut(request.session_id, request.model_name)
        {
            apply_signal_delta(session_state, state.response_delta);
        }
        if !compute_bandit_delta(&state.response_delta)?.is_zero() {
            self.response_signal_updates_total =
                self.response_signal_updates_total.saturating_add(1);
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

    pub(super) fn advance_state(&mut self, request: &TurnRequest<'_>, state: &TurnState) {
        if let Some(session_state) = self.session_state_mut(request.session_id, request.model_name)
        {
            advance_session_state(session_state, &request.turn);
        }
        if self.feedback_contexts.len() >= FEEDBACK_CONTEXT_MAX_ENTRIES {
            drop(self.feedback_contexts.shift_remove_index(0));
        }
        self.feedback_contexts.insert(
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
}
