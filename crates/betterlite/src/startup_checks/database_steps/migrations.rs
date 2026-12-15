use betterlite_db::database_reencryption::MigrationError;
use betterlite_db::database_reencryption::outcome::{
    MigrationFailure, MigrationOutcome, describe_outcome,
};
use betterlite_db::database_reencryption::runner::{MigrationRequest, migrate_if_requested};
use betterlite_db::database_refresh::native::session_is_transport_error;
use betterlite_db::database_refresh::native::{
    migration_from_session_error, migration_is_transport_error,
};
use betterlite_db::postgres_store::errors::DbError;
use secrecy::SecretString;

use super::DatabaseStepError;
use super::stored_values::StoredValuesFailure;
use crate::deployment_sync::ports::DatabaseHandle;

fn session_failure(
    source: DbError,
    secrets: &[&SecretString],
    tolerated: bool,
) -> Result<Option<MigrationOutcome>, DatabaseStepError> {
    if !(tolerated && session_is_transport_error(&source)) {
        return Err(DatabaseStepError::Session {
            source: Box::new(source),
        });
    }
    let cause =
        migration_from_session_error(source).map_err(|error| DatabaseStepError::Session {
            source: Box::new(error),
        })?;
    let failure = MigrationFailure::from_cause(cause, secrets);
    let outcome = MigrationOutcome::Failed(failure);
    tracing::warn!("{}", describe_outcome(&outcome));
    Ok(Some(outcome))
}

pub(super) async fn execute(
    handle: &DatabaseHandle,
    request: &MigrationRequest<'_>,
    secrets: [&SecretString; 2],
    tolerated: bool,
) -> Result<Option<MigrationOutcome>, DatabaseStepError> {
    let session = match handle.store.session().await {
        Ok(session) => session,
        Err(source) => return session_failure(source, &secrets, tolerated),
    };
    let linked = Some(&session);
    let log = |line: &str| -> Result<(), MigrationError> {
        tracing::warn!("{line}");
        Ok(())
    };
    migrate_if_requested(
        request,
        move || Ok::<_, MigrationFailure>(linked),
        log,
        move |failure: MigrationFailure| {
            if tolerated && migration_is_transport_error(&failure.cause) {
                Ok(failure)
            } else {
                Err(failure)
            }
        },
    )
    .await
    .map_err(|failure| DatabaseStepError::StoredValues {
        source: Box::new(StoredValuesFailure(failure)),
    })
}
