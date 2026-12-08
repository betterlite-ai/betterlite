use async_trait::async_trait;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::repository::Repository;
use betterlite_db::postgres_store::rows::KeyColumn;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::user_repository::UserRepository;
use betterlite_db::user_repository::tables::USER_TABLE;
use deadpool_postgres::Client;

use crate::member_identity::error::MemberIdentityError;
use crate::member_row_write::ports::MemberTableWrites as _;
use crate::member_row_write::store::PostgresMemberTables;

// LiteLLM's four user-table reads: get_data find_all, find_first insensitive, find_unique and find_many in.
#[async_trait]
pub trait MemberIdentityTables: Send + Sync {
    async fn user_by_id(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, MemberIdentityError>;

    async fn users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, MemberIdentityError>;

    async fn users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberIdentityError>;

    async fn user_by_email_insensitive(
        &self,
        email: &str,
    ) -> Result<Option<LiteLLMUserTable>, MemberIdentityError>;
}

pub struct PostgresMemberIdentity<'store> {
    pub store: &'store PostgresStore,
}

fn user_repository(client: &Client) -> UserRepository<'_, Client> {
    UserRepository {
        db: Some(client),
        writer_db: None,
        use_writer: false,
    }
}

#[async_trait]
impl MemberIdentityTables for PostgresMemberIdentity<'_> {
    async fn user_by_id(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, MemberIdentityError> {
        let client = self
            .store
            .session()
            .await
            .map_err(MemberIdentityError::Store)?;
        user_repository(&client)
            .find_by_id(user_id)
            .await
            .map_err(MemberIdentityError::UserQuery)
    }

    async fn users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, MemberIdentityError> {
        let client = self
            .store
            .session()
            .await
            .map_err(MemberIdentityError::Store)?;
        Repository {
            client: Some(&client),
            table: USER_TABLE,
        }
        .find_many_in(KeyColumn::Id, user_ids.to_vec())
        .await
        .map_err(MemberIdentityError::UserQuery)
    }

    async fn users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberIdentityError> {
        PostgresMemberTables::new(self.store)
            .find_users_by_email(email)
            .await
            .map_err(MemberIdentityError::UserRead)
    }

    async fn user_by_email_insensitive(
        &self,
        email: &str,
    ) -> Result<Option<LiteLLMUserTable>, MemberIdentityError> {
        let client = self
            .store
            .session()
            .await
            .map_err(MemberIdentityError::Store)?;
        Ok(user_repository(&client)
            .find_by_emails(&[email.to_owned()])
            .await
            .map_err(MemberIdentityError::UserQuery)?
            .into_iter()
            .next())
    }
}
