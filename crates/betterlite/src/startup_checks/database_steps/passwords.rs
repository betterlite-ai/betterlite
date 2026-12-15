use std::convert::Infallible;
use std::future::Future;
use std::sync::Arc;

use betterlite_db::postgres_store::errors::{DbError, backend};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_server_management::password_policy::migration::{PasswordStore, StoredPassword};
use secrecy::SecretString;

pub(super) struct PostgresPasswords {
    pub(super) store: Arc<PostgresStore>,
}

impl PasswordStore for PostgresPasswords {
    type Error = DbError;

    fn users_with_passwords(
        &self,
    ) -> impl Future<Output = Result<Vec<StoredPassword>, Self::Error>> + Send {
        async move {
            let session = self.store.session().await?;
            let rows = session
                .query(
                    "SELECT \"user_id\", \"password\" FROM \"LiteLLM_UserTable\" WHERE \"password\" IS NOT NULL",
                    &[],
                )
                .await
                .map_err(backend::<Infallible>)?;
            let mut users = Vec::with_capacity(rows.len());
            for row in rows {
                let user_id: String = row.try_get(0).map_err(backend::<Infallible>)?;
                let password: String = row.try_get(1).map_err(backend::<Infallible>)?;
                users.push(StoredPassword {
                    user_id,
                    password: SecretString::from(password),
                });
            }
            Ok(users)
        }
    }

    fn set_password(
        &self,
        user_id: &str,
        stored_hash: &str,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send {
        let store = Arc::clone(&self.store);
        let user = user_id.to_owned();
        let hash = stored_hash.to_owned();
        async move {
            let session = store.session().await?;
            session
                .execute(
                    "UPDATE \"LiteLLM_UserTable\" SET \"password\" = $2 WHERE \"user_id\" = $1",
                    &[&user, &hash],
                )
                .await
                .map_err(backend::<Infallible>)?;
            Ok(())
        }
    }
}
