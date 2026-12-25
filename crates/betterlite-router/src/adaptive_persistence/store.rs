use std::error::Error;

use async_trait::async_trait;

use crate::adaptive_classification::request_type::RequestType;
use crate::adaptive_feedback::snapshot::PersistableSessionSnapshot;
use crate::bandit_math::BanditCell;

use super::key::{SessionKey, StateKey};

// One LiteLLM_AdaptiveRouterState row as the loader reads it: the request type stays text until parsed
#[derive(Clone, Debug, PartialEq)]
pub struct StateRow {
    pub request_type: String,
    pub model_name: String,
    pub alpha: f64,
    pub beta: f64,
}

// The drained cell a flush writes: create-value and increment at once, with total_samples counted in
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StateDelta {
    pub cell: BanditCell,
    pub samples: i32,
}

// asdict(state) minus the primary-key fields, the only columns a conflict update sets
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionValues {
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

impl SessionValues {
    #[must_use]
    pub const fn from_snapshot(snapshot: &PersistableSessionSnapshot) -> Self {
        Self {
            classified_type: snapshot.classified_type,
            misalignment_count: snapshot.misalignment_count,
            stagnation_count: snapshot.stagnation_count,
            disengagement_count: snapshot.disengagement_count,
            satisfaction_count: snapshot.satisfaction_count,
            failure_count: snapshot.failure_count,
            loop_count: snapshot.loop_count,
            exhaustion_count: snapshot.exhaustion_count,
            turn_count: snapshot.turn_count,
            last_processed_turn: snapshot.last_processed_turn,
            clean_credit_awarded: snapshot.clean_credit_awarded,
            terminal_status: snapshot.terminal_status,
        }
    }
}

// The two compound-key tables behind one port: the store owns the atomic increment, adds cannot overwrite
#[async_trait]
pub trait AdaptiveStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    async fn find_state_rows(&self, router_name: &str) -> Result<Vec<StateRow>, Self::Error>;

    async fn increment_state(&self, key: &StateKey, delta: StateDelta) -> Result<(), Self::Error>;

    async fn upsert_session(
        &self,
        key: &SessionKey,
        values: &SessionValues,
    ) -> Result<(), Self::Error>;
}
