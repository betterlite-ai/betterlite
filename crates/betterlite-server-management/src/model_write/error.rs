use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::model_secrets::ModelSecretsError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_rows::ResourceRowsError;
use betterlite_error::proxy_exception::ProxyException;
use thiserror::Error;

use crate::access_group_models::ModelSyncError;
use crate::member_router_writes::error::MemberRouterError;
use crate::model_allowlist_rename::ModelAllowlistError;
use crate::model_capability_slot::SlotError;
use crate::model_create::error::{CreateFailure, STORAGE_DISABLED, field_refusal};
use crate::model_effective_fields::error::ModelFieldError;
use crate::model_team_assignment::error::ModelTeamAssignmentError;
use crate::model_write_fields::error::{Detail, MemberCallError, ModelWriteError};
use crate::team_model_cleanup::error::CleanupError;

#[derive(Debug, Error)]
pub enum Failure {
    #[error("model not found in storage")]
    Missing,
    #[error("config deployments cannot be edited")]
    Config,
    #[error("model_info.id is required")]
    Id,
    #[error("litellm_params is required")]
    Params,
    #[error("{STORAGE_DISABLED}")]
    Disabled,
    #[error("model reload degraded serving")]
    Reload(Box<ProxyException>),
    #[error(transparent)]
    Access(#[from] ModelWriteError),
    #[error(transparent)]
    Member(#[from] MemberCallError<MemberRouterError>),
    #[error(transparent)]
    Strategy(#[from] ModelFieldError),
    #[error(transparent)]
    Slot(#[from] SlotError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Table(#[from] TableError),
    #[error(transparent)]
    Row(#[from] ResourceRowsError),
    #[error(transparent)]
    Model(#[from] ModelTeamAssignmentError),
    #[error(transparent)]
    ParamsEncryption(#[from] ModelSecretsError),
    #[error(transparent)]
    Team(#[from] CleanupError),
    #[error(transparent)]
    Groups(#[from] ModelSyncError),
    #[error(transparent)]
    Allowlists(#[from] ModelAllowlistError),
    #[error("invalid stored model data")]
    Json(#[from] serde_json::Error),
}

impl Failure {
    #[must_use]
    pub fn public(self) -> CreateFailure {
        tracing::error!("Stored model write failed: {self}");
        match self {
            Self::Disabled => CreateFailure::http(500, STORAGE_DISABLED.to_owned()),
            Self::Access(error) | Self::Member(MemberCallError::Access(error)) => {
                CreateFailure::rejection(&error)
            }
            Self::Member(MemberCallError::Refused(error)) => member_failure(&error),
            Self::Strategy(error) => CreateFailure::refusal(field_refusal(&error)),
            Self::Reload(exception) => CreateFailure { exception },
            Self::Slot(
                error @ (SlotError::Ownership
                | SlotError::Stale
                | SlotError::NameConflict
                | SlotError::Unavailable
                | SlotError::Refused { .. }),
            ) => CreateFailure::http(i64::from(error.status()), error.to_string()),
            Self::Id | Self::Params | Self::Missing | Self::Config => {
                CreateFailure::http(400, self.to_string())
            }
            Self::Slot(
                SlotError::Timeout(_)
                | SlotError::Acquire(_)
                | SlotError::Database(_)
                | SlotError::Row(_)
                | SlotError::Write(_),
            )
            | Self::Database(_)
            | Self::Table(_)
            | Self::Row(_)
            | Self::Model(_)
            | Self::ParamsEncryption(_)
            | Self::Team(_)
            | Self::Groups(_)
            | Self::Allowlists(_)
            | Self::Json(_) => CreateFailure::http(400, "Stored model write failed".to_owned()),
        }
    }
}

fn member_failure(error: &MemberRouterError) -> CreateFailure {
    let Some(refusal) = error.rejection() else {
        return CreateFailure::http(400, "Could not verify model access".to_owned());
    };
    match refusal.detail {
        Detail::Proxy(exception) => CreateFailure { exception },
        Detail::Message(message) | Detail::Error(message) => {
            CreateFailure::http(i64::from(refusal.status.as_u16()), message)
        }
    }
}
