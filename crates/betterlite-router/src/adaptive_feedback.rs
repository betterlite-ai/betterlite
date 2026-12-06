pub mod error;
pub mod observation;
pub mod record;
pub mod snapshot;

mod tests;

use indexmap::IndexMap;

use crate::adaptive_classification::classifier::Classifier;
use crate::adaptive_classification::constants::OWNER_CACHE_TTL_SECONDS;
use crate::adaptive_classification::request_type::RequestType;
use crate::feedback_signals::detector::{Detector, DetectorThresholds};
use crate::feedback_signals::state::SessionState;
use crate::feedback_signals::turn::Turn;

use self::error::FeedbackError;
use self::observation::{
    CallObservation, chosen_model, last_user_content, recent_tool_results, resolve_session_key,
};
use self::record::{RecordedCall, TurnRequest};

pub const SESSION_STATE_SWEEP_THRESHOLD: usize = 1024;
pub const SESSION_STATE_MAX_RECORDS: usize = 1024;
pub const FEEDBACK_CONTEXT_MAX_ENTRIES: usize = 1024;
pub const OWNER_CACHE_TTL_MILLIS: u64 = OWNER_CACHE_TTL_SECONDS.saturating_mul(1000);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FeedbackContext {
    pub model_name: String,
    pub request_type: RequestType,
    pub user_content: Option<String>,
    pub assistant_content: Option<String>,
    pub turn_count: i64,
    pub clean_credit_awarded: bool,
    pub expires_at_millis: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FeedbackCounters {
    pub attributed: u64,
    pub without_context: u64,
    pub cross_model: u64,
    pub response_updates: u64,
}

struct SessionEntry {
    state: SessionState,
    expires_at_millis: u64,
}

pub struct AdaptiveFeedback {
    router_name: String,
    detector: Detector,
    classifier: Classifier,
    sessions: IndexMap<(String, String), SessionEntry>,
    feedback_contexts: IndexMap<String, FeedbackContext>,
    feedback_attributed_total: u64,
    feedback_without_context_total: u64,
    cross_model_feedback_total: u64,
    response_signal_updates_total: u64,
}

impl AdaptiveFeedback {
    pub fn new(router_name: String) -> Result<Self, FeedbackError> {
        Ok(Self {
            router_name,
            detector: Detector::new(DetectorThresholds::PINNED)?,
            classifier: Classifier::new()?,
            sessions: IndexMap::new(),
            feedback_contexts: IndexMap::new(),
            feedback_attributed_total: 0,
            feedback_without_context_total: 0,
            cross_model_feedback_total: 0,
            response_signal_updates_total: 0,
        })
    }

    pub fn record(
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
        let (assistant_content, tool_calls) = observation.response.as_ref().map_or_else(
            || (None, Vec::new()),
            |response| (response.content.clone(), response.tool_calls.clone()),
        );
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
        match record::record_turn(self, &request) {
            Ok(recorded) => Some(recorded),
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

    pub fn get_or_create_session_state(
        &mut self,
        session_id: &str,
        model_name: &str,
        request_type: RequestType,
        now_millis: u64,
    ) {
        if self.sessions.len() >= SESSION_STATE_SWEEP_THRESHOLD {
            self.evict_expired_session_states(now_millis);
        }
        let key = (session_id.to_owned(), model_name.to_owned());
        let expires_at_millis = now_millis.saturating_add(OWNER_CACHE_TTL_MILLIS);
        if let Some(entry) = self.sessions.shift_remove(&key) {
            self.sessions.insert(
                key,
                SessionEntry {
                    state: entry.state,
                    expires_at_millis,
                },
            );
            return;
        }
        if self.sessions.len() >= SESSION_STATE_MAX_RECORDS {
            let evicted = self.sessions.shift_remove_index(0);
            if let Some(((evicted_session_id, evicted_model_name), _entry)) = evicted {
                tracing::warn!(
                    router = %self.router_name,
                    session_id = %evicted_session_id,
                    model = %evicted_model_name,
                    limit = %SESSION_STATE_MAX_RECORDS,
                    "adaptive feedback session cap reached; evicted the least recently used session"
                );
            }
        }
        self.sessions.insert(
            key,
            SessionEntry {
                state: SessionState::new(
                    session_id.to_owned(),
                    self.router_name.clone(),
                    model_name.to_owned(),
                    request_type,
                ),
                expires_at_millis,
            },
        );
    }

    pub fn evict_expired_session_states(&mut self, now_millis: u64) {
        self.sessions
            .retain(|_key, entry| entry.expires_at_millis > now_millis);
    }

    #[must_use]
    pub fn session_state(&self, session_id: &str, model_name: &str) -> Option<&SessionState> {
        self.sessions
            .get(&(session_id.to_owned(), model_name.to_owned()))
            .map(|entry| &entry.state)
    }

    #[must_use]
    pub fn feedback_contexts(&self) -> Vec<(&str, &FeedbackContext)> {
        let mut contexts = Vec::with_capacity(self.feedback_contexts.len());
        for (session_id, context) in &self.feedback_contexts {
            contexts.push((session_id.as_str(), context));
        }
        contexts
    }

    #[must_use]
    pub fn live_feedback_context_count(&self, now_millis: u64) -> usize {
        self.feedback_contexts
            .values()
            .filter(|context| context.expires_at_millis > now_millis)
            .count()
    }

    #[must_use]
    pub const fn counters(&self) -> FeedbackCounters {
        FeedbackCounters {
            attributed: self.feedback_attributed_total,
            without_context: self.feedback_without_context_total,
            cross_model: self.cross_model_feedback_total,
            response_updates: self.response_signal_updates_total,
        }
    }

    fn session_state_mut(
        &mut self,
        session_id: &str,
        model_name: &str,
    ) -> Option<&mut SessionState> {
        self.sessions
            .get_mut(&(session_id.to_owned(), model_name.to_owned()))
            .map(|entry| &mut entry.state)
    }
}
