use std::collections::BTreeMap;

use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_server_base::key_fields::decode::TypedValue;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

use crate::bulk_user_write::error::BulkWriteError;
use crate::object_permissions::error::ObjectPermissionError;
use crate::proxy_request_contracts::ContractError;
use crate::user_contracts::bulk_new::BulkNewUserResponse;
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_server_base::key_fields::error::DecodeError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    Ids,
    Emails,
    Teams,
    Count,
    Prepare,
    Key,
    Organization,
    AuditRead,
    Audit,
    Insert,
    Roster,
    Detach,
    Publish,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Input {
    pub users: Vec<TypedValue>,
    pub caller_role: Option<UserRole>,
    pub defaults: Option<IndexMap<String, JsonData>>,
    pub stored: Vec<StoredUser>,
    pub teams: Vec<LiteLLMTeamTable>,
    pub failures: BTreeMap<Step, Vec<String>>,
    pub prepare_extra: BTreeMap<String, JsonData>,
    pub billable: u64,
    pub key_response: Option<TypedValue>,
    pub http_error: Option<JsonData>,
}

impl Default for Input {
    fn default() -> Self {
        Self {
            users: Vec::new(),
            caller_role: Some(UserRole::ProxyAdmin),
            defaults: None,
            stored: Vec::new(),
            teams: Vec::new(),
            failures: BTreeMap::new(),
            prepare_extra: BTreeMap::new(),
            billable: 0,
            key_response: None,
            http_error: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StoredUser {
    pub user_id: String,
    pub user_email: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Warning {
    pub stage: String,
    pub class: String,
    pub index: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct Answer {
    pub response: Option<BulkNewUserResponse>,
    pub failure: Option<String>,
    pub events: Vec<String>,
    pub key_fields: Vec<BTreeMap<String, JsonData>>,
    pub persisted: Vec<String>,
    pub warnings: Vec<Warning>,
    pub peak_keys: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum FixtureError {
    #[error("HTTP collaborator rejected the operation")]
    Http(JsonData),
    #[error("injected failure at {step:?}")]
    Injected { step: Step },
    #[error("{0}")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Decode(#[from] DecodeError),
    #[error("{0}")]
    Request(#[from] ContractError),
    #[error("{0}")]
    Auth(#[from] AuthError),
    #[error("{0}")]
    Write(#[from] BulkWriteError),
    #[error("{0}")]
    Permission(#[from] ObjectPermissionError),
    #[error("{0}")]
    Database(#[from] DbError),
}
