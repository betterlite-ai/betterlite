pub mod fixtures;
pub mod member;
pub mod postgres;
mod table;
mod tests;

use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::model_team_assignment::types::{ModelTable, PreparedUpdate};
use async_trait::async_trait;
use betterlite_db::model_secrets::PreparedModel;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_rows::model::ProxyModelTable;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::model_registration::JsonObject;
use member::{MemberWrite, check_identity, check_names};
use std::sync::Mutex;
use tokio::sync::AcquireError;
use tokio::time::error::Elapsed;

pub const LOCK_KEY: i64 = 5_872_301;

#[derive(Debug, thiserror::Error)]
pub enum SlotError {
    #[error("The auto router's team or model catalog is unavailable.")]
    Unavailable,
    #[error("Team members can update only their own auto routers.")]
    Ownership,
    #[error("This auto router changed. Reload it before updating.")]
    Stale,
    #[error("This auto-router name is already used by a model.")]
    NameConflict,
    #[error("{message}")]
    Refused { status: u16, message: String },
    #[error("the capability transaction exceeded 30 seconds")]
    Timeout(#[from] Elapsed),
    #[error("the capability slot is closed")]
    Acquire(#[from] AcquireError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("the database row does not decode")]
    Row(#[from] serde_json::Error),
    #[error(transparent)]
    Write(#[from] ModelTeamAssignmentError),
}

impl SlotError {
    #[must_use]
    pub const fn status(&self) -> u16 {
        match self {
            Self::Unavailable | Self::Ownership => 403,
            Self::Stale | Self::NameConflict => 409,
            Self::Refused { status, .. } => *status,
            Self::Timeout(_)
            | Self::Acquire(_)
            | Self::Database(_)
            | Self::Row(_)
            | Self::Write(_) => 500,
        }
    }
}

pub enum Mutation<'write> {
    Create(&'write PreparedModel),
    Update {
        model_id: &'write str,
        update: &'write PreparedUpdate,
        updated_by: Option<&'write str>,
        updated_at: Option<&'write str>,
    },
}

#[async_trait]
pub trait SlotTransaction: Send + Sync {
    async fn advisory_lock(&self) -> Result<(), SlotError>;
    async fn row_lock(&self, model_id: &str) -> Result<(), SlotError>;
    async fn team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, SlotError>;
    async fn models(&self, model_id: Option<&str>) -> Result<Vec<ProxyModelTable>, SlotError>;
    async fn write(&self, mutation: &Mutation<'_>) -> Result<ProxyModelTable, SlotError>;
}

#[async_trait]
pub trait SlotBackend: Send + Sync {
    async fn transact(
        &self,
        member: &MemberWrite<'_>,
        mutation: &Mutation<'_>,
    ) -> Result<ProxyModelTable, SlotError>;
}

// B378's grant supplies the database and policies; ordinary model writes need neither.
pub trait SlotGrant: Sync {
    fn slot(&self) -> Option<MemberWrite<'_>>;
}

impl SlotGrant for () {
    fn slot(&self) -> Option<MemberWrite<'_>> {
        None
    }
}

pub async fn coordinate(
    transaction: &dyn SlotTransaction,
    member: &MemberWrite<'_>,
    mutation: &Mutation<'_>,
) -> Result<ProxyModelTable, SlotError> {
    transaction.advisory_lock().await?;
    if let Some(model_id) = member.model_id {
        transaction.row_lock(model_id).await?;
    }
    let team = transaction
        .team(member.team_id)
        .await?
        .ok_or(SlotError::Unavailable)?;
    let catalog = member.catalog.ok_or(SlotError::Unavailable)?;
    member.policy.authorize_team(&team).await?;
    let rows = transaction.models(member.model_id).await?;
    if member.model_id.is_some() {
        check_identity(rows.first(), member)?;
    } else {
        check_names(&rows, catalog, &team, member)?;
    }
    member
        .policy
        .authorize_dependencies(transaction, &team)
        .await?;
    transaction.write(mutation).await
}

// Effective params are accepted at the call boundary, but no capability or tuning quota consumes them.
pub struct AutoRouterCapabilitySlot<'slot> {
    pub plain: &'slot dyn ModelTable,
    pub failure: Mutex<Option<SlotError>>,
    pub member: Option<MemberWrite<'slot>>,
    pub effective_params: &'slot JsonObject,
    pub model_id: Option<&'slot str>,
}
