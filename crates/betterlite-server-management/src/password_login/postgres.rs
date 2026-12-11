use super::error::LoginError;
use super::ports::LoginRows;
use async_trait::async_trait;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::user_repository::UserRepository;
use chrono::{DateTime, Utc};
use secrecy::{ExposeSecret as _, SecretString};

pub struct PostgresLoginRows<'store> {
    pub store: &'store PostgresStore,
}

#[async_trait]
impl LoginRows for PostgresLoginRows<'_> {
    async fn find_email(&self, email: &str) -> Result<Option<LiteLLMUserTable>, LoginError> {
        let session = self.store.session().await?;
        let repository = UserRepository {
            db: Some(&session),
            writer_db: None,
            use_writer: false,
        };
        let rows = repository.find_by_emails(&[email.to_owned()]).await?;
        Ok(rows.into_iter().next())
    }

    async fn rehash(&self, user_id: &str, password: &SecretString) -> Result<(), LoginError> {
        let session = self.store.session().await?;
        session
            .execute(
                r#"UPDATE "LiteLLM_UserTable" SET password = $2 WHERE user_id = $1"#,
                &[&user_id, &password.expose_secret()],
            )
            .await?;
        Ok(())
    }

    async fn stamp(
        &self,
        user_id: &str,
        now: DateTime<Utc>,
        breached: bool,
    ) -> Result<(), LoginError> {
        let session = self.store.session().await?;
        let timestamp = now.naive_utc();
        session.execute(r#"UPDATE "LiteLLM_UserTable" SET last_breach_check_at = $2, password_reset_required = CASE WHEN $3 THEN true ELSE password_reset_required END WHERE user_id = $1"#, &[&user_id, &timestamp, &breached]).await?;
        Ok(())
    }
}
