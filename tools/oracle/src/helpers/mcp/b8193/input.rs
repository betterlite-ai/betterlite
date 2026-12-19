use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use serde::Deserialize;
use serde_json::Value;

// the createMessage case: the key, the request params, the rows each side seeds and the budget denial the Python computes
#[derive(Debug, Deserialize)]
pub(crate) struct Input {
    #[serde(default)]
    pub token: Option<BTreeMap<String, JsonData>>,
    pub params: Value,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub team: Option<Value>,
    #[serde(default)]
    pub user: Option<Value>,
    #[serde(default)]
    pub project: Option<Value>,
    #[serde(default)]
    pub membership: Option<Value>,
    #[serde(default)]
    pub budget_denial: Option<String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub client_ip: Option<String>,
}
