use betterlite_db::postgres_store::errors::DbError;

// _delete_rows_referencing_user: the stage that failed, so the deletes after it did not run.
#[derive(Debug, thiserror::Error)]
pub enum ScimCleanupError {
    #[error("the invitations referencing the user could not be deleted")]
    Invitations(#[source] ScimReferenceError),
    #[error("the organization memberships for the user could not be deleted")]
    OrganizationMemberships(#[source] ScimReferenceError),
    #[error("the team memberships for the user could not be deleted")]
    TeamMemberships(#[source] ScimReferenceError),
}

#[derive(Debug, thiserror::Error)]
pub enum ScimReferenceError {
    #[error(transparent)]
    Session(#[from] DbError),
    #[error("the delete statement failed")]
    Statement(#[source] tokio_postgres::Error),
}
