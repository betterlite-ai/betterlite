use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::postgres_store::repository::Repository;
use betterlite_db::postgres_store::rows::KeyColumn;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::user_repository::RowDecodeError;
use betterlite_db::user_repository::tables::USER_TABLE;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

pub type UserMetadata = BTreeMap<String, IndexMap<String, Json>>;

#[derive(Debug, thiserror::Error)]
pub enum UserRowsError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error(transparent)]
    Lookup(DbError<RowDecodeError>),
}

pub type UserRowsFuture<'rows> =
    Pin<Box<dyn Future<Output = Result<Vec<LiteLLMUserTable>, UserRowsError>> + Send + 'rows>>;

pub trait UserRows: Send + Sync {
    fn users_by_id(&self, ids: &[String]) -> UserRowsFuture<'_>;
}

pub struct PostgresUserRows {
    pub store: PostgresStore,
}

impl UserRows for PostgresUserRows {
    fn users_by_id(&self, ids: &[String]) -> UserRowsFuture<'_> {
        let store = self.store.clone();
        let user_ids = ids.to_vec();
        Box::pin(async move {
            let client = store.session().await?;
            Repository {
                client: Some(&client),
                table: USER_TABLE,
            }
            .find_many_in(KeyColumn::Id, user_ids)
            .await
            .map_err(UserRowsError::Lookup)
        })
    }
}

// the resolver the page callback calls; its failure slot carries the error the callback cannot return
#[derive(Clone)]
pub struct UserMetadataResolver {
    rows: Arc<dyn UserRows>,
    pub(crate) failure: Arc<Mutex<Option<String>>>,
}

impl UserMetadataResolver {
    #[must_use]
    pub fn new(rows: Arc<dyn UserRows>) -> Self {
        Self {
            rows,
            failure: Arc::new(Mutex::new(None)),
        }
    }

    #[must_use]
    pub fn resolve(
        self,
        user_ids: Vec<Option<String>>,
    ) -> Pin<Box<dyn Future<Output = UserMetadata> + Send>> {
        Box::pin(async move {
            let ids = distinct_page_users(user_ids);
            if ids.is_empty() {
                return UserMetadata::new();
            }
            match self.rows.users_by_id(&ids).await {
                Ok(users) => user_metadata(users),
                Err(error) => {
                    let mut slot = self.failure.lock().unwrap_or_else(PoisonError::into_inner);
                    *slot = Some(error.to_string());
                    drop(slot);
                    UserMetadata::new()
                }
            }
        })
    }
}

fn distinct_page_users(user_ids: Vec<Option<String>>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut ids = Vec::new();
    for user_id in user_ids.into_iter().flatten() {
        if !user_id.is_empty() && seen.insert(user_id.clone()) {
            ids.push(user_id);
        }
    }
    ids
}

fn user_metadata(users: Vec<LiteLLMUserTable>) -> UserMetadata {
    let mut metadata = UserMetadata::new();
    for user in users {
        let mut fields = IndexMap::new();
        fields.insert(
            "user_email".to_owned(),
            user.user_email.map_or(Json::Null, Json::Text),
        );
        fields.insert(
            "user_alias".to_owned(),
            user.user_alias.map_or(Json::Null, Json::Text),
        );
        metadata.insert(user.user_id, fields);
    }
    metadata
}
