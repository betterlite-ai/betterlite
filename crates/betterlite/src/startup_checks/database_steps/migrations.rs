use betterlite_auth::auth_cached_sessions::master::is_valid as same_key;
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use deadpool_postgres::{Client, PoolError, TimeoutType};
use std::time::Duration;
use tokio::time::timeout;

use betterlite_db::database_reencryption::MigrationError;
use betterlite_db::database_reencryption::outcome::{
    MigrationFailure, MigrationOutcome, NothingToMigrate, describe_outcome,
};
use betterlite_db::database_reencryption::runner::{MigrationRequest, migrate_if_requested};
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
    if !tolerated {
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

// SecretStorage is implemented on the pooled client. Never recycle it with an open
// transaction if rotation fails, exceeds its deadline or is cancelled by startup.
struct RotationSession(Option<Client>);

impl Drop for RotationSession {
    fn drop(&mut self) {
        if let Some(client) = self.0.take() {
            drop(Client::take(client));
        }
    }
}

pub(super) async fn execute(
    handle: &DatabaseHandle,
    request: &MigrationRequest<'_>,
    secrets: [&SecretString; 2],
    tolerated: bool,
) -> Result<Option<MigrationOutcome>, DatabaseStepError> {
    let [previous, current] = secrets;
    let skip = if request.salt_key_is_set {
        Some(NothingToMigrate::SaltKeyEncryptsStoredValues)
    } else if same_key(previous, Some(current)) {
        Some(NothingToMigrate::NothingLeftToMigrate)
    } else {
        None
    };
    if let Some(reason) = skip {
        let outcome = MigrationOutcome::Nothing(reason);
        tracing::warn!("{}", describe_outcome(&outcome));
        return Ok(Some(outcome));
    }
    let expired = || DbError::Pool {
        source: PoolFailure {
            driver: PoolError::Timeout(TimeoutType::Wait),
        },
    };
    let session = match timeout(Duration::from_secs(5), handle.store.session()).await {
        Ok(Ok(client)) => client,
        Ok(Err(source)) => return session_failure(source, &secrets, tolerated),
        Err(_elapsed) => return session_failure(expired(), &secrets, tolerated),
    };
    let mut guard = RotationSession(Some(session));
    let client = guard.0.as_ref().ok_or(DatabaseStepError::NoPool)?;
    let result = timeout(Duration::from_secs(30), rotate(client, request, &secrets)).await;
    let failure = match result {
        Ok(Ok(outcome)) => {
            drop(guard.0.take());
            return Ok(outcome);
        }
        Ok(Err(failure)) => failure,
        Err(_elapsed) => return session_failure(expired(), &secrets, tolerated),
    };
    if tolerated && migration_is_transport_error(&failure.cause) {
        return Ok(Some(MigrationOutcome::Failed(failure)));
    }
    Err(DatabaseStepError::StoredValues {
        source: Box::new(StoredValuesFailure(failure)),
    })
}

async fn rotate(
    client: &Client,
    request: &MigrationRequest<'_>,
    secrets: &[&SecretString],
) -> Result<Option<MigrationOutcome>, MigrationFailure> {
    let db_failure = |error| MigrationFailure::from_cause(MigrationError::Write(error), secrets);
    client
        .batch_execute("BEGIN; SET LOCAL statement_timeout = '5s'")
        .await
        .map_err(db_failure)?;
    let log = |line: &str| -> Result<(), MigrationError> {
        tracing::warn!("{line}");
        Ok(())
    };
    let outcome = migrate_if_requested(request, || Ok(Some(client)), log, Err).await?;
    client.batch_execute("COMMIT").await.map_err(db_failure)?;
    Ok(outcome)
}
