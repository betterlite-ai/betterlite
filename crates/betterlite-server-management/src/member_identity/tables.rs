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

// Which of the four reads runs, so the query lives in one place and each trait method names its own.
enum UserRead<'query> {
    Id(&'query str),
    Ids(Vec<String>),
    Email(&'query str),
    InsensitiveEmail(&'query str),
}

const fn user_repository(client: &Client) -> UserRepository<'_, Client> {
    UserRepository {
        db: Some(client),
        writer_db: None,
        use_writer: false,
    }
}

impl PostgresMemberIdentity<'_> {
    async fn read_users(
        &self,
        read: UserRead<'_>,
    ) -> Result<Vec<LiteLLMUserTable>, MemberIdentityError> {
        match read {
            UserRead::Id(user_id) => {
                let client = self.session().await?;
                let found = user_repository(&client)
                    .find_by_id(user_id)
                    .await
                    .map_err(|source| MemberIdentityError::UserQuery(Box::new(source)))?;
                Ok(found.into_iter().collect())
            }
            UserRead::Ids(user_ids) => {
                let client = self.session().await?;
                Repository {
                    client: Some(&client),
                    table: USER_TABLE,
                }
                .find_many_in(KeyColumn::Id, user_ids)
                .await
                .map_err(|source| MemberIdentityError::UserQuery(Box::new(source)))
            }
            UserRead::Email(email) => PostgresMemberTables::new(self.store)
                .find_users_by_email(email)
                .await
                .map_err(|source| MemberIdentityError::UserRead(Box::new(source))),
            UserRead::InsensitiveEmail(email) => {
                let client = self.session().await?;
                user_repository(&client)
                    .find_by_emails(&[email.to_owned()])
                    .await
                    .map_err(|source| MemberIdentityError::UserQuery(Box::new(source)))
            }
        }
    }

    async fn session(&self) -> Result<Client, MemberIdentityError> {
        self.store
            .session()
            .await
            .map_err(|source| MemberIdentityError::Store(Box::new(source)))
    }
}

#[async_trait]
impl MemberIdentityTables for PostgresMemberIdentity<'_> {
    async fn user_by_id(
        &self,
        user_id: &str,
    ) -> Result<Option<LiteLLMUserTable>, MemberIdentityError> {
        Ok(self.read_users(UserRead::Id(user_id)).await?.pop())
    }

    async fn users_by_ids(
        &self,
        user_ids: &[String],
    ) -> Result<Vec<LiteLLMUserTable>, MemberIdentityError> {
        self.read_users(UserRead::Ids(user_ids.to_vec())).await
    }

    async fn users_by_email(
        &self,
        email: &str,
    ) -> Result<Vec<LiteLLMUserTable>, MemberIdentityError> {
        self.read_users(UserRead::Email(email)).await
    }

    async fn user_by_email_insensitive(
        &self,
        email: &str,
    ) -> Result<Option<LiteLLMUserTable>, MemberIdentityError> {
        Ok(self
            .read_users(UserRead::InsensitiveEmail(email))
            .await?
            .into_iter()
            .next())
    }
}
