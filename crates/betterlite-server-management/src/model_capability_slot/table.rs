use super::{AutoRouterCapabilitySlot, Mutation, SlotError};
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::model_team_assignment::store::deployment_from_row;
use crate::model_team_assignment::types::{ModelTable, PreparedUpdate, StoredDeployment};
use async_trait::async_trait;
use betterlite_db::model_secrets::PreparedModel;
use std::sync::PoisonError;

#[async_trait]
impl ModelTable for AutoRouterCapabilitySlot<'_> {
    async fn create(
        &self,
        model: &PreparedModel,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        let Some(member) = &self.member else {
            return self.plain.create(model).await;
        };
        match member
            .backend
            .transact(member, &Mutation::Create(model))
            .await
        {
            Ok(row) => deployment_from_row(&row),
            Err(error) => Err(self.remember(error)),
        }
    }
    async fn update(
        &self,
        model_id: &str,
        update: &PreparedUpdate,
    ) -> Result<StoredDeployment, ModelTeamAssignmentError> {
        let Some(member) = &self.member else {
            return self.plain.update(model_id, update).await;
        };
        let mutation = Mutation::Update {
            model_id,
            update,
            updated_by: None,
            updated_at: None,
        };
        match member.backend.transact(member, &mutation).await {
            Ok(row) => deployment_from_row(&row),
            Err(error) => Err(self.remember(error)),
        }
    }
}

impl AutoRouterCapabilitySlot<'_> {
    // ModelTable's older error contract has no HTTP conflict variant; the caller recovers the typed failure.
    fn remember(&self, error: SlotError) -> ModelTeamAssignmentError {
        *self.failure.lock().unwrap_or_else(PoisonError::into_inner) = Some(error);
        ModelTeamAssignmentError::Failure {
            message: "capability slot refused the model write".to_owned(),
        }
    }
}
