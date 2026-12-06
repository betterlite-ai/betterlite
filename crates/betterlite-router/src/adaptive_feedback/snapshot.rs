use serde::{Deserialize, Serialize};

use crate::adaptive_classification::request_type::RequestType;
use crate::feedback_signals::state::SessionState;

// asdict(state) without the four transcript fields: persisted rows keep counts and bookkeeping only
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistableSessionSnapshot {
    pub session_id: String,
    pub router_name: String,
    pub model_name: String,
    pub classified_type: RequestType,
    pub misalignment_count: i64,
    pub stagnation_count: i64,
    pub disengagement_count: i64,
    pub satisfaction_count: i64,
    pub failure_count: i64,
    pub loop_count: i64,
    pub exhaustion_count: i64,
    pub turn_count: i64,
    pub last_processed_turn: i64,
    pub clean_credit_awarded: bool,
    pub terminal_status: Option<i64>,
}

impl From<&SessionState> for PersistableSessionSnapshot {
    fn from(state: &SessionState) -> Self {
        Self {
            session_id: state.session_id.clone(),
            router_name: state.router_name.clone(),
            model_name: state.model_name.clone(),
            classified_type: state.classified_type,
            misalignment_count: state.misalignment_count,
            stagnation_count: state.stagnation_count,
            disengagement_count: state.disengagement_count,
            satisfaction_count: state.satisfaction_count,
            failure_count: state.failure_count,
            loop_count: state.loop_count,
            exhaustion_count: state.exhaustion_count,
            turn_count: state.turn_count,
            last_processed_turn: state.last_processed_turn,
            clean_credit_awarded: state.clean_credit_awarded,
            terminal_status: state.terminal_status,
        }
    }
}
