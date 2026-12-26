use betterlite_server_base::key_fields::values::{InsensitiveContains, MatchMode};

use crate::key_query_plan::sql::{RenderedQuery, SqlValue};
use crate::user_contracts::search::{UserSearchTerm, UserSearchWhere};
use crate::user_search_predicate::{
    organization_membership_sql, user_search_sql, user_search_where, user_term_sql,
};

use super::SearchParams;

// LiteLLM's where dict and paging, in the order ui_view_users builds them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserQuery {
    pub user_id: Option<InsensitiveContains>,
    pub user_email: Option<InsensitiveContains>,
    pub organization_ids: Option<Vec<String>>,
    pub search: Option<UserSearchWhere>,
    pub skip: i64,
    pub take: i64,
}

impl UserQuery {
    #[must_use]
    pub fn from_params(params: &SearchParams, organization_ids: Option<Vec<String>>) -> Self {
        Self {
            user_id: contains(params.user_id.as_deref()),
            user_email: contains(params.user_email.as_deref()),
            organization_ids,
            search: user_search_where(params.search.as_deref()),
            skip: params
                .page
                .saturating_sub(1)
                .saturating_mul(params.page_size),
            take: params.page_size,
        }
    }

    // The same fragments Prisma renders for the dict, bound left to right in dict order.
    #[must_use]
    pub fn predicate_sql(&self, params: &mut Vec<SqlValue>) -> String {
        let mut parts: Vec<String> = Vec::new();
        let term = UserSearchTerm {
            user_id: self.user_id.clone(),
            user_email: self.user_email.clone(),
        };
        if self.user_id.is_some() || self.user_email.is_some() {
            parts.push(user_term_sql(&term, params));
        }
        if let Some(organization_ids) = &self.organization_ids {
            parts.push(organization_membership_sql(organization_ids, params));
        }
        if let Some(search) = &self.search {
            parts.push(user_search_sql(search, params));
        }
        parts.join(" AND ")
    }

    // find_many(where, skip, take, order={"created_at": "desc"}): no count, no tiebreaker.
    #[must_use]
    pub fn rendered_sql(&self) -> RenderedQuery {
        let mut params: Vec<SqlValue> = Vec::new();
        let predicate = self.predicate_sql(&mut params);
        let offset = bind(&mut params, SqlValue::BigInt(self.skip));
        let limit = bind(&mut params, SqlValue::BigInt(self.take));
        let where_clause = if predicate.is_empty() {
            String::new()
        } else {
            format!(" WHERE {predicate}")
        };
        RenderedQuery {
            sql: format!(
                "SELECT \"user_id\", \"user_email\" FROM \"LiteLLM_UserTable\"{where_clause} ORDER BY \"created_at\" DESC OFFSET {offset} LIMIT {limit}"
            ),
            params,
        }
    }
}

fn contains(value: Option<&str>) -> Option<InsensitiveContains> {
    let text = value.filter(|text| !text.is_empty())?;
    Some(InsensitiveContains {
        contains: text.to_owned(),
        mode: MatchMode::Insensitive,
    })
}

fn bind(params: &mut Vec<SqlValue>, value: SqlValue) -> String {
    params.push(value);
    let index = params.len();
    format!("${index}")
}
