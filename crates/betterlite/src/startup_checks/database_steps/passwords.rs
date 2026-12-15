use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::password_policy::migration::{PasswordStore, StoredPassword};
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;
use tokio::time::timeout as time_limit;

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
    pub(super) originals: Mutex<BTreeMap<String, SecretString>>,
    pub(super) attempted: AtomicUsize,
    pub(super) rewritten: AtomicUsize,
}

impl PostgresPasswords {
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
        let session = time_limit(self.timeout, self.store.session())
            .await
            .map_err(|_elapsed| PasswordStoreError::Timeout {
                operation: "session",
                after: self.timeout,
            })??;
        let rows = time_limit(self.timeout, session.query(SELECT_PASSWORDS_SQL, &[]))
            .await
            .map_err(|_elapsed| PasswordStoreError::Timeout {
                operation: "read",
                after: self.timeout,
            })?
            .map_err(backend::<Infallible>)?;
        let mut users = Vec::with_capacity(rows.len());
        for row in rows {
            let user_id: String = row.try_get(0).map_err(backend::<Infallible>)?;
            let password: String = row.try_get(1).map_err(backend::<Infallible>)?;
            let secret = SecretString::from(password);
            {
                let mut originals = self
                    .originals
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                let _previous = originals.insert(user_id.clone(), secret.clone());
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
            let originals = self
                .originals
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            originals.get(user_id).cloned()
        };
        let Some(original) = snapshot else {
            tracing::warn!(
                "the password migration skipped a user without a stored password: {user_id}"
            );
            return Ok(());
        };
        let original_text = original.expose_secret();
        let session = time_limit(self.timeout, self.store.session())
            .await
            .map_err(|_elapsed| PasswordStoreError::Timeout {
                operation: "session",
                after: self.timeout,
            })??;
        let changed = time_limit(
            self.timeout,
            session.execute(
                UPDATE_PASSWORD_SQL,
                &[&user_id, &stored_hash, &original_text],
            ),
        )
        .await
        .map_err(|_elapsed| PasswordStoreError::Timeout {
            operation: "update",
            after: self.timeout,
        })?
        .map_err(backend::<Infallible>)?;
        self.note_update(changed, user_id);
        Ok(())
    }
}
