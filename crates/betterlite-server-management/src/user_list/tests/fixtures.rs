#![cfg(test)]

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_user_lookup::error::{UserLookupError, UserReadFailure};
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::table_ops::rows::RowDecoder as _;
use serde_json::json;
use std::io;
use std::sync::Mutex;

use super::super::UserListStore;
use super::super::error::UserListError;
use super::super::query::UserListQuery;
use super::super::scope::UserSource;

pub(super) fn caller(role: &str, user_id: Option<&str>) -> Principal {
    serde_json::from_value(json!({"principal_type":"human", "subject":"caller", "auth_method":"api_key", "roles":[role], "user":user_id.map(|id| json!({"id":id}))})).unwrap()
}

pub(super) fn user(id: &str) -> LiteLLMUserTable {
    serde_json::from_value(json!({"user_id":id})).unwrap()
}

pub(super) enum Lookup {
    Found(Option<Box<LiteLLMUserTable>>),
    Missing,
    Failure,
}

#[async_trait]
impl UserSource for Lookup {
    async fn user(&self, _user_id: &str) -> Result<Option<LiteLLMUserTable>, UserLookupError> {
        match self {
            Self::Found(row) => Ok(row.as_deref().cloned()),
            Self::Missing => Err(UserLookupError::UserMissing(UserReadFailure {
                user_id: String::from("caller"),
                cause: Box::new(io::Error::other("missing")),
            })),
            Self::Failure => Err(UserLookupError::PreLookup(Box::new(CacheFailure))),
        }
    }
}

pub(super) fn memberships(items: &[(&str, &str)]) -> Lookup {
    let rows: Vec<_> = items.iter().map(|(id, role)| json!({"user_id":"caller", "organization_id":id, "user_role":role, "created_at":"2024-01-01T00:00:00Z", "updated_at":"2024-01-01T00:00:00Z"})).collect();
    Lookup::Found(Some(Box::new(
        serde_json::from_value(json!({"user_id":"caller", "organization_memberships":rows}))
            .unwrap(),
    )))
}

pub(super) struct Store {
    pub(super) rows: Vec<LiteLLMUserTable>,
    pub(super) total: i64,
    pub(super) calls: Mutex<Vec<String>>,
}

#[async_trait]
impl UserListStore for Store {
    async fn page(
        &self,
        query: &UserListQuery,
        order: &str,
    ) -> Result<Vec<LiteLLMUserTable>, UserListError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("page:{:?}:{order}", query.organization_ids));
        Ok(self.rows.clone())
    }
    async fn count(&self, query: &UserListQuery) -> Result<i64, UserListError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("count:{:?}", query.organization_ids));
        Ok(self.total)
    }
    async fn key_count(&self, user_id: &str) -> Result<i64, UserListError> {
        let mut calls = self.calls.lock().unwrap();
        calls.push(format!("key:{user_id}"));
        Ok(i64::try_from(calls.len()).unwrap())
    }
}

pub(super) struct InvalidRow;

#[async_trait]
impl UserListStore for InvalidRow {
    async fn page(
        &self,
        _query: &UserListQuery,
        _order: &str,
    ) -> Result<Vec<LiteLLMUserTable>, UserListError> {
        Ok(vec![LiteLLMUserTable::decode_row(r#"{"user_id":null}"#)?])
    }
    async fn count(&self, _query: &UserListQuery) -> Result<i64, UserListError> {
        Ok(0)
    }
    async fn key_count(&self, _user_id: &str) -> Result<i64, UserListError> {
        Ok(0)
    }
}

pub(super) mod lookup;
pub(super) mod postgres;

#[derive(Debug, thiserror::Error)]
#[error("cache failed")]
struct CacheFailure;
