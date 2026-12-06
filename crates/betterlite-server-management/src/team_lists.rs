use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::team_repository::decoder::{TeamRecord, TeamRecordError};
use deadpool_postgres::Client;
use serde_json::Number;

use crate::team_fields::tables::{raw_team_table, team_table};
use crate::team_limits::memberships::MembershipError;
use crate::team_list_query::TeamListQueryError;
use crate::team_list_query::TeamListRejection;

pub mod legacy;
pub mod params;
pub mod ui;
pub mod v2;

mod tests;

// CommonProxyErrors.db_not_connected_error.value, the legacy route's missing-database answer
pub const DB_NOT_CONNECTED: &str = "DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys";
// list_team_v2's f-string with prisma_client=None
pub const V2_NO_DB: &str = "No db connected. prisma client=None";
pub const UI_NO_DB: &str = "No db connected";

#[derive(Debug, thiserror::Error)]
pub enum TeamListError {
    #[error(transparent)]
    Query(#[from] TeamListQueryError),
    #[error("Invalid status value. Currently only 'deleted' is supported.")]
    InvalidStatus,
    #[error(transparent)]
    Memberships(#[from] MembershipError),
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("a stored team list row cannot be read")]
    StoredRow(#[source] serde_json::Error),
}

impl TeamListError {
    #[must_use]
    pub const fn rejection(&self) -> Option<&TeamListRejection> {
        match self {
            Self::Query(TeamListQueryError::Rejected(rejection)) => Some(rejection),
            Self::Query(
                TeamListQueryError::Database(_)
                | TeamListQueryError::Record(_)
                | TeamListQueryError::Row(_)
                | TeamListQueryError::Contract(_)
                | TeamListQueryError::Lookup(_)
                | TeamListQueryError::Caller(_)
                | TeamListQueryError::AccessGroup(_)
                | TeamListQueryError::Count { .. },
            )
            | Self::InvalidStatus
            | Self::Memberships(_)
            | Self::Database(_)
            | Self::StoredRow(_) => None,
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum UiError {
    #[error(transparent)]
    Database(#[from] DbError),
    #[error("a stored team row cannot be decoded")]
    Record(#[from] TeamRecordError),
}

// the generated Prisma client validates a NULL required list into an empty list, for every team and key model this task reads
const REQUIRED_LIST_FIELDS: [&str; 9] = [
    "admins",
    "members",
    "models",
    "team_member_permissions",
    "access_group_ids",
    "policies",
    "default_team_member_models",
    "allowed_cache_controls",
    "allowed_routes",
];

// Prisma hands a Float column to Python as a float, so a response writes 0.0 where jsonb writes 0
pub(super) const TEAM_FLOAT_FIELDS: [&str; 3] = ["spend", "max_budget", "soft_budget"];

// a stored row reaches the response models the way Prisma's generated client reads it
pub(super) fn normalize_prisma_row(record: &mut TeamRecord, float_fields: &[&str]) {
    for name in REQUIRED_LIST_FIELDS {
        let Some(value) = record.fields.get_mut(name) else {
            continue;
        };
        if matches!(value, JsonData::Null) {
            *value = JsonData::Array(Vec::new());
        }
    }
    for name in float_fields {
        let Some(JsonData::Number(number)) = record.fields.get_mut(*name) else {
            continue;
        };
        let Some(float) = number.as_f64().and_then(Number::from_f64) else {
            continue;
        };
        *number = float;
    }
}

// the team table read opens its session through the same store the rest of the team reads use
pub(super) async fn team_session(client: PrismaClient<'_>) -> Result<Client, TeamListQueryError> {
    let repository = team_table(Some(client))?;
    let store = raw_team_table(&repository).store;
    store.session().await.map_err(TeamListQueryError::from)
}
