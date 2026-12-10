use super::error::{HttpDetail, HttpFailure, PatchFailure, unexpected};
use super::store::{PatchStore, StoredRow, stored_row};
use crate::model_capability_slot::member::MemberWrite;
use crate::model_capability_slot::{Mutation, SlotError};
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::model_team_assignment::types::PreparedUpdate;
use crate::model_team_assignment::types::StoredDeployment;
use async_trait::async_trait;
use axum::http::StatusCode;
use std::sync::{Mutex, PoisonError};

pub(crate) struct SlotPatchStore<'store> {
    pub plain: &'store dyn PatchStore,
    pub member: Option<MemberWrite<'store>>,
    pub failure: Mutex<Option<SlotError>>,
}

#[async_trait]
impl PatchStore for SlotPatchStore<'_> {
    fn connected(&self) -> bool {
        self.plain.connected()
    }
    async fn read(&self, model_id: &str) -> Result<Option<StoredRow>, ModelTeamAssignmentError> {
        self.plain.read(model_id).await
    }
    async fn update(
        &self,
        model_id: &str,
        update: &PreparedUpdate,
        updated_by: &str,
        updated_at: &str,
    ) -> Result<StoredRow, ModelTeamAssignmentError> {
        let Some(member) = &self.member else {
            return self
                .plain
                .update(model_id, update, updated_by, updated_at)
                .await;
        };
        let mutation = Mutation::Update {
            model_id,
            update,
            updated_by: Some(updated_by),
            updated_at: Some(updated_at),
        };
        match member.backend.transact(member, &mutation).await {
            Ok(row) => stored_row(&row),
            Err(error) => {
                *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
                Err(ModelTeamAssignmentError::Failure {
                    message: "capability slot refused the model write".to_owned(),
                })
            }
        }
    }
}

impl SlotPatchStore<'_> {
    pub(crate) fn finish(
        &self,
        result: Result<StoredDeployment, PatchFailure>,
    ) -> Result<StoredDeployment, PatchFailure> {
        let failure = self
            .failure
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(error) = failure {
            if matches!(
                error,
                SlotError::Timeout(_)
                    | SlotError::Acquire(_)
                    | SlotError::Database(_)
                    | SlotError::Row(_)
                    | SlotError::Write(_)
            ) {
                return Err(unexpected(&error));
            }
            return Err(PatchFailure::Http(HttpFailure {
                status: StatusCode::from_u16(error.status())
                    .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                detail: HttpDetail::Message(error.to_string()),
            }));
        }
        result
    }
}
