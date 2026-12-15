use betterlite_auth::auth_cached_sessions::master::is_valid as same_key;
use betterlite_db::database_reencryption::registry::SecretColumn;
use betterlite_db::database_reencryption::storage::{SecretRow, SecretStorage};
use betterlite_db::postgres_store::diagnostics::PoolFailure;
use deadpool_postgres::{Client, PoolError, TimeoutType};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::time::timeout;
use tokio_postgres::error::SqlState;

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

// Never recycle a session with modified settings or an uncertain transaction outcome.
pub(super) struct MigrationSession(pub(super) Option<Client>);

impl Drop for MigrationSession {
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
    } else {
        same_key(previous, Some(current)).then_some(NothingToMigrate::NothingLeftToMigrate)
    };
    if let Some(reason) = skip {
        let outcome = MigrationOutcome::Nothing(reason);
        tracing::warn!("{}", describe_outcome(&outcome));
        return Ok(Some(outcome));
    }
    let session = match timeout(Duration::from_secs(5), handle.store.session()).await {
        Ok(Ok(client)) => MigrationSession(Some(client)),
        Ok(Err(source)) => return session_failure(source, &secrets, tolerated),
        Err(_elapsed) => {
            let source = DbError::Pool {
                source: PoolFailure {
                    driver: PoolError::Timeout(TimeoutType::Wait),
                },
            };
            return session_failure(source, &secrets, tolerated);
        }
    };
    let storage = RotationStorage {
        client: session.0.as_ref().ok_or(DatabaseStepError::NoPool)?,
        expired: AtomicBool::new(false),
    };
    rotate(&storage, request, tolerated).await
}

async fn rotate(
    storage: &RotationStorage<'_>,
    request: &MigrationRequest<'_>,
    tolerated: bool,
) -> Result<Option<MigrationOutcome>, DatabaseStepError> {
    let log = |line: &str| {
        tracing::warn!("{line}");
        Ok(())
    };
    migrate_if_requested(
        request,
        || Ok(Some(storage)),
        log,
        |mut failure| {
            let expired = storage.expired.load(Ordering::Relaxed);
            if expired {
                failure.message.push_str(" (operation timed out)");
                tracing::warn!("{}", failure.message);
            }
            if tolerated && (expired || migration_is_transport_error(&failure.cause)) {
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

struct RotationStorage<'db> {
    client: &'db Client,
    expired: AtomicBool,
}

impl RotationStorage<'_> {
    async fn bounded<T, F>(
        &self,
        operation: F,
        cause: fn(tokio_postgres::Error) -> MigrationError,
    ) -> Result<T, MigrationError>
    where
        F: Future<Output = Result<T, MigrationError>> + Send,
    {
        match timeout(Duration::from_secs(10), operation).await {
            Err(_elapsed) => {
                self.expired.store(true, Ordering::Relaxed);
                // SecretStorage carries a driver error for reads and writes, including client timeouts.
                Err(cause(tokio_postgres::Error::__private_api_timeout()))
            }
            Ok(Err(error)) => {
                if let MigrationError::Read(source) | MigrationError::Write(source) = &error
                    && source.code() == Some(&SqlState::QUERY_CANCELED)
                    && source.as_db_error().is_some_and(|db| {
                        db.message() == "canceling statement due to statement timeout"
                    })
                {
                    self.expired.store(true, Ordering::Relaxed);
                }
                Err(error)
            }
            Ok(Ok(value)) => Ok(value),
        }
    }
}

impl SecretStorage for RotationStorage<'_> {
    async fn secret_columns(&self) -> Result<Vec<SecretColumn>, MigrationError> {
        self.bounded(
            async {
                self.client
                    .batch_execute("SET statement_timeout = '5s'")
                    .await
                    .map_err(MigrationError::Read)?;
                self.client.secret_columns().await
            },
            MigrationError::Read,
        )
        .await
    }

    async fn rows(&self, column: &SecretColumn) -> Result<Vec<SecretRow>, MigrationError> {
        self.bounded(self.client.rows(column), MigrationError::Read)
            .await
    }

    async fn replace(
        &self,
        column: &SecretColumn,
        old: &str,
        new: &str,
        primary_key: &str,
    ) -> Result<bool, MigrationError> {
        self.bounded(
            self.client.replace(column, old, new, primary_key),
            MigrationError::Write,
        )
        .await
    }
}
