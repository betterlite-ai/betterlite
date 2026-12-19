use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_router::adaptive_persistence::key::{SessionKey, StateKey};
use betterlite_router::adaptive_persistence::store::{
    AdaptiveStore, SessionValues, StateDelta, StateRow,
};
use thiserror::Error;

use super::wire::{RowInput, Snapshot, StateRowOutput, number, signal};
use crate::router_probes::error::OperationError;

// the twelve non-key columns of LiteLLM_AdaptiveRouterSession, in the way the probe's wire reports them
const SESSION_FIELDS: [&str; 12] = [
    "classified_type",
    "clean_credit_awarded",
    "disengagement_count",
    "exhaustion_count",
    "failure_count",
    "last_processed_turn",
    "loop_count",
    "misalignment_count",
    "satisfaction_count",
    "stagnation_count",
    "terminal_status",
    "turn_count",
];

#[derive(Clone, Copy, Debug, Error)]
#[error("the probe store refused the write")]
pub(super) struct Refused;

#[derive(Clone, Debug, Default)]
struct StoredState {
    alpha: f64,
    beta: f64,
    total_samples: i64,
}

struct FakeDb {
    states: BTreeMap<(String, String, String), StoredState>,
    sessions: BTreeMap<(String, String, String), Snapshot>,
    state_writes: usize,
    session_writes: usize,
    fields: Option<(Vec<String>, Vec<String>)>,
}

// the two tables behind the AdaptiveStore port, keyed by text so an unknown request type reaches the loader
pub(super) struct FakeStore {
    db: Mutex<FakeDb>,
    fail_state: BTreeSet<String>,
    fail_sessions: BTreeSet<String>,
}

// the store's counters at one step boundary, read under one lock
pub(super) struct Progress {
    pub(super) state_writes: usize,
    pub(super) session_writes: usize,
    pub(super) state_rows: usize,
    pub(super) session_rows: usize,
    pub(super) session_fields: (Vec<String>, Vec<String>),
}

impl FakeStore {
    pub(super) fn new(
        router_name: &str,
        rows: &[RowInput],
        fail_state: &[String],
        fail_sessions: &[String],
    ) -> Result<Self, OperationError> {
        let mut states = BTreeMap::new();
        for row in rows {
            states.insert(
                (
                    router_name.to_owned(),
                    row.request_type.clone(),
                    row.model_name.clone(),
                ),
                StoredState {
                    alpha: number(&row.alpha, "rows.alpha")?,
                    beta: number(&row.beta, "rows.beta")?,
                    total_samples: 0,
                },
            );
        }
        Ok(Self {
            db: Mutex::new(FakeDb {
                states,
                sessions: BTreeMap::new(),
                state_writes: 0,
                session_writes: 0,
                fields: None,
            }),
            fail_state: fail_state.iter().cloned().collect(),
            fail_sessions: fail_sessions.iter().cloned().collect(),
        })
    }

    pub(super) fn progress(&self) -> Progress {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        Progress {
            state_writes: db.state_writes,
            session_writes: db.session_writes,
            state_rows: db.states.len(),
            session_rows: db.sessions.len(),
            session_fields: db.fields.clone().unwrap_or_default(),
        }
    }

    // the dump step's stored rows: the state table's deltas and the session table's snapshots
    pub(super) fn rows(&self) -> (Vec<StateRowOutput>, Vec<Snapshot>) {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        let mut states = Vec::with_capacity(db.states.len());
        for ((_router, request_type, model), state) in &db.states {
            states.push(StateRowOutput {
                request_type: request_type.clone(),
                model_name: model.clone(),
                alpha: signal(state.alpha),
                beta: signal(state.beta),
                total_samples: state.total_samples,
            });
        }
        let sessions = db.sessions.values().cloned().collect();
        drop(db);
        (states, sessions)
    }
}

fn update_fields() -> Vec<String> {
    SESSION_FIELDS
        .iter()
        .map(|name| (*name).to_owned())
        .collect()
}

fn create_fields() -> Vec<String> {
    let mut fields = update_fields();
    for name in ["session_id", "router_name", "model_name"] {
        fields.push(name.to_owned());
    }
    fields.sort();
    fields
}

fn snapshot(key: &SessionKey, values: &SessionValues) -> Snapshot {
    Snapshot {
        session_id: key.session_id.clone(),
        router_name: key.router_name.clone(),
        model_name: key.model_name.clone(),
        classified_type: values.classified_type,
        misalignment_count: values.misalignment_count,
        stagnation_count: values.stagnation_count,
        disengagement_count: values.disengagement_count,
        satisfaction_count: values.satisfaction_count,
        failure_count: values.failure_count,
        loop_count: values.loop_count,
        exhaustion_count: values.exhaustion_count,
        turn_count: values.turn_count,
        last_processed_turn: values.last_processed_turn,
        clean_credit_awarded: values.clean_credit_awarded,
        terminal_status: values.terminal_status,
    }
}

#[async_trait]
impl AdaptiveStore for FakeStore {
    type Error = Refused;

    async fn find_state_rows(&self, router_name: &str) -> Result<Vec<StateRow>, Refused> {
        let db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        let rows = db
            .states
            .iter()
            .filter(|((router, _request_type, _model), _state)| router == router_name)
            .map(|((_router, request_type, model), state)| StateRow {
                request_type: request_type.clone(),
                model_name: model.clone(),
                alpha: state.alpha,
                beta: state.beta,
            })
            .collect();
        drop(db);
        Ok(rows)
    }

    async fn increment_state(&self, key: &StateKey, delta: StateDelta) -> Result<(), Refused> {
        let mut db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        db.state_writes = db.state_writes.saturating_add(1);
        if self.fail_state.contains(&key.model_name) {
            return Err(Refused);
        }
        let entry = db
            .states
            .entry((
                key.router_name.clone(),
                key.request_type.to_string(),
                key.model_name.clone(),
            ))
            .or_default();
        // float_arithmetic is denied; multiplying by one is exact, so the fused step adds the delta
        entry.alpha = entry.alpha.mul_add(1.0_f64, delta.cell.alpha);
        entry.beta = entry.beta.mul_add(1.0_f64, delta.cell.beta);
        entry.total_samples = entry.total_samples.saturating_add(i64::from(delta.samples));
        drop(db);
        Ok(())
    }

    async fn upsert_session(
        &self,
        key: &SessionKey,
        values: &SessionValues,
    ) -> Result<(), Refused> {
        let mut db = self.db.lock().unwrap_or_else(PoisonError::into_inner);
        db.session_writes = db.session_writes.saturating_add(1);
        if self.fail_sessions.contains(&key.session_id) {
            return Err(Refused);
        }
        db.sessions.insert(
            (
                key.session_id.clone(),
                key.router_name.clone(),
                key.model_name.clone(),
            ),
            snapshot(key, values),
        );
        db.fields = Some((create_fields(), update_fields()));
        drop(db);
        Ok(())
    }
}
