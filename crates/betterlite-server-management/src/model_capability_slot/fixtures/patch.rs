#![cfg(test)]

use crate::model_capability_slot::SlotError;
use crate::model_patch::error::PatchFailure;
use crate::model_patch::error::unknown_model;
use crate::model_patch::slot::SlotPatchStore;
use crate::model_patch::store::{PatchStore, StoredRow};
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::model_team_assignment::types::PreparedUpdate;
use async_trait::async_trait;
use axum::http::StatusCode;
use std::sync::Mutex;

struct Store(bool);

#[async_trait]
impl PatchStore for Store {
    fn connected(&self) -> bool {
        self.0
    }
    async fn read(&self, _model_id: &str) -> Result<Option<StoredRow>, ModelTeamAssignmentError> {
        Err(ModelTeamAssignmentError::NoDatabase)
    }
    async fn update(
        &self,
        _model_id: &str,
        _update: &PreparedUpdate,
        _updated_by: &str,
        _updated_at: &str,
    ) -> Result<StoredRow, ModelTeamAssignmentError> {
        Err(ModelTeamAssignmentError::NoDatabase)
    }
}

pub async fn preserves_slot_failures() {
    let mut slot = SlotPatchStore {
        plain: &Store(false),
        member: None,
        failure: Mutex::new(None),
    };
    assert!(!slot.connected());
    slot.plain = &Store(true);
    assert!(slot.connected());
    assert!(matches!(
        slot.read("id").await,
        Err(ModelTeamAssignmentError::NoDatabase)
    ));
    *slot.failure.lock().unwrap() = Some(SlotError::Stale);
    let result = slot.finish(Err(unknown_model("id")));
    assert!(
        matches!(result, Err(PatchFailure::Http(failure)) if failure.status == StatusCode::CONFLICT)
    );
    *slot.failure.lock().unwrap() = Some(SlotError::Write(ModelTeamAssignmentError::NoDatabase));
    assert!(matches!(
        slot.finish(Err(unknown_model("id"))),
        Err(PatchFailure::Proxy(_))
    ));
    assert!(matches!(
        slot.finish(Err(unknown_model("id"))),
        Err(PatchFailure::Proxy(_))
    ));
}
