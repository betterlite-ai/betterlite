use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::user_roles::UserRole;
use betterlite_db::team_rows::member::Member;
use betterlite_server_base::key_fields::values::Amount;
use chrono::{DateTime, Utc};
use serde::Serialize;

use super::user_row::UserRow;
use crate::proxy_request_contracts::user::{NewUserRequestTeam, TeamUserRole};
use crate::user_contracts::bulk_new::BulkNewUserItem;

pub const BULK_NEW_USER_CONCURRENCY: usize = 10;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RowFailure {
    pub index: usize,
    pub user_id: Option<String>,
    pub user_email: Option<String>,
    pub error: String,
}

#[derive(Debug, Clone)]
pub struct PendingUser {
    pub index: usize,
    pub request: BulkNewUserItem,
    pub user_id: String,
    pub teams: Vec<NewUserRequestTeam>,
}

#[derive(Debug, Clone)]
pub struct PreparedUser {
    pub pending: PendingUser,
    pub row: UserRow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TeamAssignment {
    pub user_id: String,
    pub user_email: Option<String>,
    pub role: TeamUserRole,
    pub max_budget_in_team: Option<Amount>,
}

// added is a set because LiteLLM builds a frozenset of the submitted ids, duplicates included
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamWrite {
    pub team_id: String,
    pub after: Vec<Member>,
    pub added: BTreeSet<String>,
    pub failed: BTreeMap<String, String>,
}

// one LiteLLM_UserTable row as create_many takes it; the JSON columns are pre-serialized strings
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UserCreateData {
    pub user_id: String,
    pub user_email: Option<String>,
    pub user_alias: Option<String>,
    pub user_role: Option<UserRole>,
    pub team_id: Option<String>,
    pub max_budget: Option<Amount>,
    pub spend: Amount,
    pub models: Vec<String>,
    pub metadata: String,
    pub max_parallel_requests: Option<i64>,
    pub tpm_limit: Option<i64>,
    pub rpm_limit: Option<i64>,
    pub budget_duration: Option<String>,
    pub budget_reset_at: Option<DateTime<Utc>>,
    pub allowed_cache_controls: Vec<String>,
    pub sso_user_id: Option<String>,
    pub object_permission_id: Option<String>,
    pub teams: Vec<String>,
    pub model_max_budget: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MembershipData {
    pub team_id: String,
    pub user_id: String,
    pub budget_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RosterData {
    pub members_with_roles: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TeamsData {
    pub teams: Vec<String>,
}
