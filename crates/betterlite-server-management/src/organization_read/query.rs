use crate::key_query_plan::sql::SqlValue;

// the organization_id restriction a list read applies: none, one exact id, or a membership id list
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OrganizationScope {
    All,
    Exact(String),
    In(Vec<String>),
}

// the Prisma where kwargs list_organization builds: the id restriction plus an insensitive alias contains
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrganizationQuery {
    pub scope: OrganizationScope,
    pub alias: Option<String>,
}

pub struct WhereSql {
    pub clause: String,
    pub params: Vec<SqlValue>,
}

#[must_use]
pub fn organization_where(query: &OrganizationQuery) -> WhereSql {
    let mut params: Vec<SqlValue> = Vec::new();
    let mut parts: Vec<String> = Vec::new();
    match &query.scope {
        OrganizationScope::All => {}
        OrganizationScope::Exact(organization_id) => {
            params.push(SqlValue::Text(organization_id.clone()));
            parts.push(format!("o.\"organization_id\" = ${}", params.len()));
        }
        OrganizationScope::In(organization_ids) => {
            params.push(SqlValue::TextList(organization_ids.clone()));
            parts.push(format!(
                "o.\"organization_id\" = ANY(${}::text[])",
                params.len()
            ));
        }
    }
    if let Some(alias) = &query.alias {
        params.push(SqlValue::Text(format!("%{alias}%")));
        parts.push(format!("o.\"organization_alias\" ILIKE ${}", params.len()));
    }
    let clause = if parts.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", parts.join(" AND "))
    };
    WhereSql { clause, params }
}
