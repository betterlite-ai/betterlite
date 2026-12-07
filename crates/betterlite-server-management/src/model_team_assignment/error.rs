use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::model_secrets::ModelSecretsError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_rows::ResourceRowsError;
use betterlite_models::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use thiserror::Error;

use super::ptu::PtuPricingError;
use crate::model_write_fields::error::ModelWriteError;
use crate::team_model_cleanup::error::CleanupError;
use crate::team_models::error::TeamModelsError;

// Every refusal and storage failure the four model management entry points can answer with.
#[derive(Debug, Error)]
pub enum ModelTeamAssignmentError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Table(#[from] TableError),
    #[error(transparent)]
    Rows(#[from] ResourceRowsError),
    #[error(transparent)]
    Secrets(#[from] ModelSecretsError),
    #[error(transparent)]
    Write(#[from] ModelWriteError),
    #[error(transparent)]
    TeamModels(#[from] TeamModelsError),
    #[error(transparent)]
    Cleanup(#[from] CleanupError),
    #[error(transparent)]
    Ptu(#[from] PtuPricingError),
    #[error("the model row does not decode")]
    Row {
        #[source]
        source: serde_json::Error,
    },
    #[error("No db connected")]
    NoDatabase,
    #[error(
        "PTU cost attribution is disabled, so {} cannot be set. Set \
         {PTU_COST_ATTRIBUTION_ENV_VAR}=true to enable it.",
        .supplied.join(", ")
    )]
    PtuDisabled { supplied: Vec<&'static str> },
    #[error("{message}")]
    PtuInvalid { message: String },
    #[error("{message}")]
    Failure { message: String },
}
