use betterlite_auth::auth_cached_sessions::master::is_valid as same_key;
use betterlite_db::database_reencryption::MigrationError;
use betterlite_db::database_reencryption::registry::SecretColumn;
use betterlite_db::database_reencryption::storage::{SecretRow, SecretStorage};
use deadpool_postgres::Client;
use futures_util::future::{Either, select};
use std::future::pending;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::sync::mpsc::{Sender, channel};
use tokio::time::{error::Elapsed, timeout};

use betterlite_db::database_reencryption::outcome::{
    MigrationFailure, MigrationOutcome, NothingToMigrate, describe_outcome,
};
use betterlite_db::database_reencryption::runner::{MigrationRequest, migrate_if_requested};
use betterlite_db::database_refresh::native::DatabaseFailureRef::Migration;
use betterlite_db::database_refresh::native::migration_from_session_error;
use betterlite_db::postgres_store::errors::DbError;
use secrecy::SecretString;

use super::DatabaseStepError;
use crate::deployment_sync::ports::DatabaseHandle;

// The driver cause stays reachable through the field, while Debug and Display use the scrubbed failure.
#[derive(Debug, thiserror::Error)]
#[error("{}", .0.message)]
pub struct StoredValuesFailure(pub MigrationFailure);

#[derive(Debug, Clone, Copy)]
pub enum Operation {
    Connect,
    Read,
    Write,
}
#[derive(Debug, thiserror::Error)]
#[error("stored value {operation:?} timed out after {limit:?}")]
pub struct Deadline {
    pub operation: Operation,
    pub limit: Duration,
    #[source]
    pub source: Elapsed,
}
#[derive(Debug)]
pub enum RotationOutcome {
    Reported(Box<MigrationOutcome>),
    TimedOut(Deadline),
}
type RotationResult = Result<Option<RotationOutcome>, DatabaseStepError>;

async fn bounded<F>(operation: Operation, future: F) -> Result<F::Output, Deadline>
where
    F: Future,
{
    let limit = match operation {
        Operation::Connect => Duration::from_secs(5),
        Operation::Read | Operation::Write => Duration::from_secs(10),
    };
    timeout(limit, future).await.map_err(|source| Deadline {
        operation,
        limit,
        source,
    })
}

fn session_failure(source: DbError, secrets: &[&SecretString], tolerated: bool) -> RotationResult {
    if !tolerated {
        return Err(DatabaseStepError::Session(Box::new(source)));
    }
    let cause = migration_from_session_error(source).map_err(Box::new)?;
    let failure = MigrationFailure::from_cause(cause, secrets);
    let outcome = MigrationOutcome::Failed(failure);
    tracing::warn!("{}", describe_outcome(&outcome));
    Ok(Some(RotationOutcome::Reported(Box::new(outcome))))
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
) -> RotationResult {
    let [previous, current] = secrets;
    let skip = if request.salt_key_is_set {
        Some(NothingToMigrate::SaltKeyEncryptsStoredValues)
    } else {
        same_key(previous, Some(current)).then_some(NothingToMigrate::NothingLeftToMigrate)
    };
    if let Some(reason) = skip {
        let outcome = MigrationOutcome::Nothing(reason);
        tracing::warn!("{}", describe_outcome(&outcome));
        return Ok(Some(RotationOutcome::Reported(Box::new(outcome))));
    }
    let timed_out = |failure| {
        tracing::warn!(
            "{failure}. Keep LITELLM_MIGRATE_FROM_MASTER_KEY set and restart the proxy."
        );
        if tolerated {
            Ok(Some(RotationOutcome::TimedOut(failure)))
        } else {
            Err(DatabaseStepError::Deadline(failure))
        }
    };
    let session = match bounded(Operation::Connect, handle.store.session()).await {
        Ok(Ok(client)) => MigrationSession(Some(client)),
        Ok(Err(source)) => return session_failure(source, &secrets, tolerated),
        Err(deadline) => return timed_out(deadline),
    };
    let client = session.0.as_ref().ok_or(DatabaseStepError::NoPool)?;
    let (deadlines, mut expired) = channel(1);
    let storage = RotationStorage {
        client,
        expired: AtomicBool::new(false),
        deadlines,
    };
    let run = Box::pin(migrate(&storage, request, tolerated));
    match select(run, Box::pin(expired.recv())).await {
        Either::Left((result, _)) => result,
        Either::Right((deadline, _)) => timed_out(deadline.ok_or(DatabaseStepError::NoPool)?),
    }
}

async fn migrate(
    storage: &RotationStorage<'_>,
    request: &MigrationRequest<'_>,
    tolerated: bool,
) -> RotationResult {
    let log = |line: &str| {
        tracing::warn!("{line}");
        Ok(())
    };
    let policy = |mut failure: MigrationFailure| {
        let expired = storage.expired.load(Ordering::Relaxed);
        if expired {
            failure.message.push_str(" (operation timed out)");
            tracing::warn!("{}", failure.message);
        }
        if tolerated && (expired || Migration(&failure.cause).is_transport_error()) {
            Ok(failure)
        } else {
            Err(failure)
        }
    };
    migrate_if_requested(request, || Ok(Some(storage)), log, policy)
        .await
        .map(|report| report.map(Box::new).map(RotationOutcome::Reported))
        .map_err(|failure| DatabaseStepError::StoredValues {
            source: Box::new(StoredValuesFailure(failure)),
        })
}

struct RotationStorage<'db> {
    client: &'db Client,
    expired: AtomicBool,
    deadlines: Sender<Deadline>,
}

impl RotationStorage<'_> {
    async fn transaction<T, F>(&self, operation: Operation, query: F) -> Result<T, MigrationError>
    where
        F: Future<Output = Result<T, MigrationError>> + Send,
    {
        let cause: fn(tokio_postgres::Error) -> MigrationError = match operation {
            Operation::Connect | Operation::Read => MigrationError::Read,
            Operation::Write => MigrationError::Write,
        };
        let run = async {
            self.client
                .batch_execute("BEGIN; SET LOCAL statement_timeout = '10s'")
                .await
                .map_err(cause)?;
            let result = match timeout(Duration::from_secs(8), query).await {
                Ok(result) => result,
                Err(source) => {
                    self.expired.store(true, Ordering::Relaxed);
                    let deadline = Deadline {
                        operation,
                        limit: Duration::from_secs(8),
                        source,
                    };
                    // SecretStorage only accepts driver failures. Wake the outer select to discard this session.
                    let _sent = self.deadlines.try_send(deadline);
                    pending::<Result<T, MigrationError>>().await
                }
            };
            let value = result?;
            self.client.batch_execute("COMMIT").await.map_err(cause)?;
            Ok(value)
        };
        match bounded(operation, run).await {
            Ok(result) => result,
            Err(deadline) => {
                // SecretStorage only accepts driver failures. Wake the outer select to discard this session.
                let _sent = self.deadlines.try_send(deadline);
                pending().await
            }
        }
    }
}

impl SecretStorage for RotationStorage<'_> {
    async fn secret_columns(&self) -> Result<Vec<SecretColumn>, MigrationError> {
        self.transaction(Operation::Read, self.client.secret_columns())
            .await
    }

    async fn rows(&self, column: &SecretColumn) -> Result<Vec<SecretRow>, MigrationError> {
        self.transaction(Operation::Read, self.client.rows(column))
            .await
    }

    async fn replace(
        &self,
        column: &SecretColumn,
        old: &str,
        new: &str,
        primary_key: &str,
    ) -> Result<bool, MigrationError> {
        self.transaction(
            Operation::Write,
            self.client.replace(column, old, new, primary_key),
        )
        .await
    }
}

mod tests;
