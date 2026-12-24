use betterlite_server_base::key_fields::values::{InsensitiveContains, MatchMode};

use super::query::UserListQuery;
use crate::key_query_plan::sql::SqlValue;
use crate::user_contracts::search::UserSearchTerm;
use crate::user_search_predicate::{
    organization_membership_sql, user_search_sql, user_search_where, user_term_sql,
};

#[must_use]
pub(super) fn comma_values(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .collect()
}

pub fn predicate(query: &UserListQuery, params: &mut Vec<SqlValue>) -> String {
    let mut parts = Vec::new();
    if let Some(role) = query.role.as_ref().filter(|text| !text.is_empty()) {
        let value = bind(params, SqlValue::Text(role.clone()));
        parts.push(format!("\"user_role\" = {value}"));
    }
    id_and_email(query, params, &mut parts);
    if let Some(team) = &query.team {
        let value = bind(params, SqlValue::Text(team.clone()));
        parts.push(format!("{value} = ANY(\"teams\")"));
    }
    if let Some(sso) = &query.sso_user_ids {
        let value = bind(params, SqlValue::TextList(comma_values(sso)));
        parts.push(format!("\"sso_user_id\" = ANY({value})"));
    }
    if let Some(raw) = &query.organization_ids {
        let ids = comma_values(raw);
        if !ids.is_empty() {
            parts.push(organization_membership_sql(&ids, params));
        }
    }
    if let Some(search) = user_search_where(query.search.as_deref()) {
        parts.push(user_search_sql(&search, params));
    }
    if parts.is_empty() {
        String::from("TRUE")
    } else {
        parts.join(" AND ")
    }
}

fn id_and_email(query: &UserListQuery, params: &mut Vec<SqlValue>, parts: &mut Vec<String>) {
    let mut term = UserSearchTerm {
        user_id: None,
        user_email: query.user_email.as_ref().map(|email| InsensitiveContains {
            contains: email.clone(),
            mode: MatchMode::Insensitive,
        }),
    };
    if let Some(raw) = query.user_ids.as_ref().filter(|text| !text.is_empty()) {
        let ids = comma_values(raw);
        if let [id] = ids.as_slice() {
            term.user_id = Some(InsensitiveContains {
                contains: id.clone(),
                mode: MatchMode::Insensitive,
            });
        } else {
            let value = bind(params, SqlValue::TextList(ids));
            parts.push(format!("\"user_id\" = ANY({value})"));
        }
    }
    if term.user_id.is_some() || term.user_email.is_some() {
        parts.push(user_term_sql(&term, params));
    }
}

pub(super) fn bind(params: &mut Vec<SqlValue>, value: SqlValue) -> String {
    params.push(value);
    format!("${}", params.len())
}
