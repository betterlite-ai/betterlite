use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::identity_rows::user::LiteLLMUserTable;

use crate::user_contracts::list::UserListResponse;
use error::UserListError;
use query::UserListQuery;
use scope::UserSource;

pub mod error;
pub mod filter;
pub mod postgres;
pub mod projection;
pub mod query;
pub mod scope;
pub mod sort;
mod tests;

#[async_trait]
pub trait UserListStore: Send + Sync {
    async fn page(
        &self,
        query: &UserListQuery,
        order: &str,
    ) -> Result<Vec<LiteLLMUserTable>, UserListError>;
    async fn count(&self, query: &UserListQuery) -> Result<i64, UserListError>;
    async fn key_count(&self, user_id: &str) -> Result<i64, UserListError>;
}

pub async fn list_users(
    store: Option<&dyn UserListStore>,
    users: Option<&dyn UserSource>,
    caller: &Principal,
    mut query: UserListQuery,
) -> Result<UserListResponse, UserListError> {
    let database = store.ok_or(UserListError::NoDatabase)?;
    query.organization_ids =
        scope::organization_scope(caller, query.organization_ids.as_deref(), users).await?;
    let order = sort::order_sql(query.sort_by.as_deref(), &query.sort_order)?;
    let rows = database.page(&query, &order).await?;
    let total = database.count(&query).await?;
    let mut counts = BTreeMap::new();
    for row in &rows {
        let count = database.key_count(&row.user_id).await?;
        counts.insert(row.user_id.clone(), count);
    }
    let quotient = total
        .checked_div(query.page_size)
        .ok_or(UserListError::Pagination)?;
    let remainder = total
        .checked_rem(query.page_size)
        .ok_or(UserListError::Pagination)?;
    let total_pages = quotient.saturating_add(i64::from(remainder != 0));
    let projected = rows
        .into_iter()
        .map(|user| {
            let key_count = counts.get(&user.user_id).copied().unwrap_or_default();
            projection::project(user, key_count)
        })
        .collect();
    Ok(UserListResponse {
        users: projected,
        total,
        page: query.page,
        page_size: query.page_size,
        total_pages,
    })
}
