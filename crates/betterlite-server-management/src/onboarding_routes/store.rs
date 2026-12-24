use std::future::Future;

use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::rows::RowCodec as _;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::user_repository::UserRepository;
use betterlite_db::user_repository::tables::USER_TABLE;
use chrono::{DateTime, Utc};

use super::error::OnboardingError;
use crate::user_invitation::InvitationRecord;

pub trait Accounts: Send + Sync {
    fn user(
        &self,
        id: &str,
    ) -> impl Future<Output = Result<LiteLLMUserTable, OnboardingError>> + Send;
    fn accept(
        &self,
        link: &InvitationRecord,
        hash: &str,
        clock: fn() -> DateTime<Utc>,
    ) -> impl Future<Output = Result<LiteLLMUserTable, OnboardingError>> + Send;
    fn release(
        &self,
        link: &InvitationRecord,
        at: DateTime<Utc>,
    ) -> impl Future<Output = Result<(), OnboardingError>> + Send;
}

const RESERVE: &str = r#"UPDATE "LiteLLM_InvitationLink"
 SET is_accepted = true, updated_at = $2, updated_by = $3
 WHERE id = $1 AND is_accepted = false"#;
const PASSWORD: &str = r#"UPDATE "LiteLLM_UserTable" AS entry
 SET password = $2, password_reset_required = false, last_breach_check_at = NULL
 WHERE user_id = $1 RETURNING row_to_json(entry)::text"#;
const STAMP: &str = r#"UPDATE "LiteLLM_InvitationLink"
 SET accepted_at = $2, updated_at = $2, updated_by = $3 WHERE id = $1"#;
const RELEASE: &str = r#"UPDATE "LiteLLM_InvitationLink"
 SET is_accepted = false, accepted_at = NULL, updated_at = $2, updated_by = $3
 WHERE id = $1 AND is_accepted = true"#;

impl Accounts for PostgresStore {
    async fn user(&self, id: &str) -> Result<LiteLLMUserTable, OnboardingError> {
        let session = self.session().await?;
        let users = UserRepository {
            db: Some(&session),
            writer_db: None,
            use_writer: true,
        };
        users.find_by_id(id).await?.ok_or(OnboardingError::NoUser)
    }

    async fn accept(
        &self,
        link: &InvitationRecord,
        hash: &str,
        clock: fn() -> DateTime<Utc>,
    ) -> Result<LiteLLMUserTable, OnboardingError> {
        let mut writer = self.session().await?;
        let transaction = writer.transaction().await?;
        let count = transaction
            .execute(RESERVE, &[&link.id, &clock().naive_utc(), &link.user_id])
            .await?;
        if count == 0 {
            return Err(OnboardingError::Used);
        }
        let row = transaction
            .query_opt(PASSWORD, &[&link.user_id, &hash])
            .await?
            .ok_or(OnboardingError::NoUser)?;
        let user = USER_TABLE.decode(&row)?.ok_or(OnboardingError::NoUser)?;
        transaction
            .execute(STAMP, &[&link.id, &clock().naive_utc(), &link.user_id])
            .await?;
        transaction.commit().await?;
        Ok(user)
    }

    async fn release(
        &self,
        link: &InvitationRecord,
        at: DateTime<Utc>,
    ) -> Result<(), OnboardingError> {
        // The password has committed. Only the invitation becomes retryable.
        let writer = self.session().await?;
        writer
            .execute(RELEASE, &[&link.id, &at.naive_utc(), &link.user_id])
            .await?;
        Ok(())
    }
}
