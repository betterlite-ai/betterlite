use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
pub(crate) struct Input {
    pub(crate) calls: Vec<Call>,
}

#[derive(Deserialize)]
pub(crate) struct Call {
    pub(crate) route: Route,
    #[serde(default)]
    pub(crate) body: Value,
    #[serde(default)]
    pub(crate) query: BTreeMap<String, String>,
    #[serde(default)]
    pub(crate) rows: Option<Vec<Row>>,
    pub(crate) caller: Caller,
    #[serde(default)]
    pub(crate) failure: Option<String>,
    #[serde(default)]
    pub(crate) failure_kind: Option<String>,
    #[serde(default)]
    pub(crate) cache_failure: bool,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Route {
    Create,
    Update,
    Delete,
    List,
    Info,
}

#[derive(Deserialize)]
pub(crate) struct Caller {
    pub(crate) user_id: String,
    pub(crate) user_role: String,
}

#[derive(Deserialize)]
pub(crate) struct Row {
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) jwt_issuer: String,
    pub(crate) jwt_claim_name: String,
    pub(crate) jwt_claim_value: String,
    pub(crate) token: String,
    #[serde(default)]
    pub(crate) description: Option<String>,
    pub(crate) is_active: bool,
    #[serde(default)]
    pub(crate) created_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(crate) updated_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub(crate) created_by: Option<String>,
    #[serde(default)]
    pub(crate) updated_by: Option<String>,
}
