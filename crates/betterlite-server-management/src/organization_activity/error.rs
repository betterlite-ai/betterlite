use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::user_repository::RowDecodeError;

use super::DailyActivityFailure;

#[derive(Debug, thiserror::Error)]
pub enum OrganizationActivityError {
    #[error("the database is not connected")]
    DatabaseNotConnected,
    #[error("User is not org_admin for Organization= {organization_id}.")]
    Forbidden { organization_id: String },
    #[error("the organization database read failed")]
    Database(#[source] DbError),
    #[error("the organization read failed")]
    Organizations(#[source] DbError<RowDecodeError>),
    #[error(transparent)]
    Activity(#[from] DailyActivityFailure),
}
