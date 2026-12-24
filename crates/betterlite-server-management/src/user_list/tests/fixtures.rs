#![cfg(test)]

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::{Principal, UserIdentity};
use betterlite_auth::auth_user_lookup::error::{UserLookupError, UserReadFailure};
use betterlite_db::budget_permission_rows::OrganizationMembership;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::table_ops::rows::RowDecoder as _;
use std::io;
use std::sync::Mutex;

use super::super::UserListStore;
use super::super::error::UserListError;
use super::super::query::UserListQuery;
use super::super::scope::UserSource;

pub(super) fn caller(role: &str, user_id: Option<&str>) -> Principal {
    let mut principal: Principal = serde_json::from_str(
        r#"{"principal_type":"human","subject":"caller","auth_method":"api_key"}"#,
    )
    .unwrap();
    principal.roles = vec![serde_json::from_str(&serde_json::to_string(role).unwrap()).unwrap()];
    principal.user = user_id.map(|id| UserIdentity {
        id: String::from(id),
        external_id: None,
        user_name: None,
        email: None,
        display_name: None,
    });
    principal
}

pub(super) fn user(id: &str) -> LiteLLMUserTable {
    let mut row: LiteLLMUserTable = serde_json::from_str(r#"{"user_id":""}"#).unwrap();
    row.user_id = String::from(id);
    row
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
    let template: OrganizationMembership = serde_json::from_str(
        r#"{"user_id":"caller","organization_id":"","created_at":"2024-01-01T00:00:00Z","updated_at":"2024-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    let rows = items
        .iter()
        .map(|(id, role)| OrganizationMembership {
            organization_id: String::from(*id),
            user_role: Some(String::from(*role)),
            ..template.clone()
        })
        .collect();
    let mut row = user("caller");
    row.organization_memberships = Some(rows);
    Lookup::Found(Some(Box::new(row)))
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
