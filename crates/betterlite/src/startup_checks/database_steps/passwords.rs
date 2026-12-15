use std::collections::BTreeMap;
use std::convert::Infallible;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use super::migrations::MigrationSession;
use betterlite_db::key_hash::KeyHash;
use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::password_policy::migration::{PasswordStore, StoredPassword};
use deadpool_postgres::Client;
use secrecy::SecretString;
use thiserror::Error;
use tokio::time::{Instant, timeout as time_limit};
use tokio_postgres::error::SqlState;

pub(super) const PASSWORD_HASH_WORKERS: usize = 2;
const SELECT_PASSWORDS_SQL: &str =
    "SELECT \"user_id\", \"password\" FROM \"LiteLLM_UserTable\" WHERE \"password\" IS NOT NULL";
const UPDATE_PASSWORD_SQL: &str = "UPDATE \"LiteLLM_UserTable\" SET \"password\" = $2, \"updated_at\" = (NOW() AT TIME ZONE 'UTC') WHERE \"user_id\" = $1 AND \"password\" = $3";

pub(super) const PASSWORD_MIGRATION_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Error)]
pub enum PasswordStoreError {
    #[error("the password migration database operation failed")]
    Database {
        #[from]
        source: DbError,
    },
    #[error("the password migration {operation} timed out after {after:?}")]
    Timeout {
        operation: &'static str,
        after: Duration,
    },
}

pub(super) struct PostgresPasswords {
    pub(super) store: Arc<PostgresStore>,
    pub(super) timeout: Duration,
    pub(super) originals: Mutex<BTreeMap<String, KeyHash>>,
    pub(super) attempted: AtomicUsize,
    pub(super) rewritten: AtomicUsize,
}

impl PostgresPasswords {
    async fn session(&self) -> Result<Client, PasswordStoreError> {
        time_limit(self.timeout, self.store.session())
            .await
            .map_err(|_elapsed| PasswordStoreError::Timeout {
                operation: "session",
                after: self.timeout,
            })?
            .map_err(PasswordStoreError::from)
    }

    async fn bounded<T, F>(
        &self,
        operation: &'static str,
        future: F,
    ) -> Result<T, PasswordStoreError>
    where
        F: Future<Output = Result<T, tokio_postgres::Error>> + Send,
    {
        let timeout = PasswordStoreError::Timeout {
            operation,
            after: self.timeout,
        };
        match time_limit(self.timeout, future).await {
            Err(_elapsed) => Err(timeout),
            Ok(Err(error)) if error.code() == Some(&SqlState::QUERY_CANCELED) => Err(timeout),
            Ok(Err(error)) => Err(PasswordStoreError::from(backend::<Infallible>(error))),
            Ok(Ok(value)) => Ok(value),
        }
    }

    async fn transaction<'session>(
        &self,
        session: &'session mut Client,
    ) -> Result<deadpool_postgres::Transaction<'session>, tokio_postgres::Error> {
        let tx = session.transaction().await?;
        tx.batch_execute(&format!(
            "SET LOCAL statement_timeout = {}",
            self.timeout.as_millis()
        ))
        .await?;
        Ok(tx)
    }

    fn note_update(&self, changed: u64, user_id: &str) {
        if changed > 0 {
            let _rewrite = self.rewritten.fetch_add(1, Ordering::SeqCst);
            return;
        }
        tracing::warn!(
            "the password migration skipped a user whose password changed after it was read: {user_id}"
        );
    }
}

impl PasswordStore for PostgresPasswords {
    type Error = PasswordStoreError;

    async fn users_with_passwords(&self) -> Result<Vec<StoredPassword>, Self::Error> {
        let mut session = self.session().await?;
        let rows = self
            .bounded("read", async {
                let tx = self.transaction(&mut session).await?;
                tx.query(SELECT_PASSWORDS_SQL, &[]).await
            })
            .await?;
        let mut users = Vec::with_capacity(rows.len());
        for row in rows {
            let user_id: String = row.try_get(0).map_err(backend::<Infallible>)?;
            let password: String = row.try_get(1).map_err(backend::<Infallible>)?;
            let secret = SecretString::from(password.as_str());
            {
                let mut originals = self
                    .originals
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let _previous = originals.insert(user_id.clone(), KeyHash::from(password));
            }
            users.push(StoredPassword {
                user_id,
                password: secret,
            });
        }
        Ok(users)
    }

    async fn set_password(&self, user_id: &str, stored_hash: &str) -> Result<(), Self::Error> {
        let _attempt = self.attempted.fetch_add(1, Ordering::SeqCst);
        let snapshot = {
            let mut originals = self
                .originals
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            originals.remove(user_id)
        };
        let Some(original) = snapshot else {
            tracing::warn!(
                "the password migration skipped a user without a stored password: {user_id}"
            );
            return Ok(());
        };
        let replacement = KeyHash::from(stored_hash);
        let mut guard = MigrationSession(Some(self.session().await?));
        let session = guard.0.as_mut().ok_or(DbError::NoDbConnected)?;
        let started = Instant::now();
        let changed = self
            .bounded("update", async {
                let tx = self.transaction(session).await?;
                // PostgreSQL can disable statement_timeout before firing deferred triggers at commit.
                tx.batch_execute("SET CONSTRAINTS ALL IMMEDIATE").await?;
                let affected = tx
                    .execute(UPDATE_PASSWORD_SQL, &[&user_id, &replacement, &original])
                    .await?;
                let left = self.timeout.saturating_sub(started.elapsed());
                let remaining = left.as_millis().max(1);
                tx.batch_execute(&format!("SET LOCAL statement_timeout = {remaining}"))
                    .await?;
                tx.commit().await?;
                Ok(affected)
            })
            .await?;
        drop(guard.0.take());
        self.note_update(changed, user_id);
        Ok(())
    }
}
