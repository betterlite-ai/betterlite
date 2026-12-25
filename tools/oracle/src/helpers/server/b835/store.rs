use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_models::model_registration::JsonObject;
use betterlite_server_management::model_patch::store::{PatchStore, StoredRow};
use betterlite_server_management::model_team_assignment::error::ModelTeamAssignmentError;
use betterlite_server_management::model_team_assignment::types::PreparedUpdate;

use super::StoreFailure;
use super::rows::row_of;

const READ_FAILURE: &str = "the row read failed";
const WRITE_FAILURE: &str = "the write failed";

pub(super) struct FakeStore {
    connected: bool,
    row: Mutex<Option<StoredRow>>,
    failure: StoreFailure,
}

impl FakeStore {
    pub(super) const fn new(
        connected: bool,
        row: Option<StoredRow>,
        failure: StoreFailure,
    ) -> Self {
        Self {
            connected,
            row: Mutex::new(row),
            failure,
        }
    }

    pub(super) fn row(&self) -> Option<StoredRow> {
        self.row
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl PatchStore for FakeStore {
    fn connected(&self) -> bool {
        self.connected
    }

    async fn read(&self, _model_id: &str) -> Result<Option<StoredRow>, ModelTeamAssignmentError> {
        match self.failure {
            StoreFailure::Read => Err(ModelTeamAssignmentError::Failure {
                message: String::from(READ_FAILURE),
            }),
            StoreFailure::None | StoreFailure::Write => Ok(self.row()),
        }
    }

    async fn update(
        &self,
        _model_id: &str,
        update: &PreparedUpdate,
        updated_by: &str,
        _updated_at: &str,
    ) -> Result<StoredRow, ModelTeamAssignmentError> {
        match self.failure {
            StoreFailure::Write => {
                return Err(ModelTeamAssignmentError::Failure {
                    message: String::from(WRITE_FAILURE),
                });
            }
            StoreFailure::None | StoreFailure::Read => {}
        }
        let parse = |source: serde_json::Error| ModelTeamAssignmentError::Row { source };
        let params: JsonObject = serde_json::from_str(&update.litellm_params).map_err(parse)?;
        let info: JsonObject = serde_json::from_str(&update.model_info).map_err(parse)?;
        let blocked = update
            .blocked
            .unwrap_or_else(|| self.row().is_some_and(|row| row.deployment.blocked));
        let row = row_of(&update.model_name, params, info, blocked, updated_by);
        *self.row.lock().unwrap_or_else(PoisonError::into_inner) = Some(row.clone());
        Ok(row)
    }
}
