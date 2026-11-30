use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
pub(crate) struct Input {
    pub(super) calls: Vec<Call>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Route {
    List,
    Retrieve,
    Content,
}

#[derive(Deserialize)]
pub(super) struct Call {
    pub(super) route: Route,
    pub(super) vector_store_id: String,
    #[serde(default)]
    pub(super) file_id: String,
    #[serde(default)]
    pub(super) query: String,
    #[serde(default)]
    pub(super) alias: bool,
    #[serde(default)]
    pub(super) headers: Vec<(String, String)>,
    #[serde(default)]
    pub(super) body: Option<Value>,
    #[serde(default)]
    pub(super) registry: Option<Vec<LiteLlmManagedVectorStore>>,
    #[serde(default)]
    pub(super) require_managed_files: bool,
    #[serde(default)]
    pub(super) caller: Caller,
    #[serde(default)]
    pub(super) reply: Option<Value>,
    #[serde(default)]
    pub(super) reply_headers: Vec<(String, String)>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
pub(super) struct Caller {
    pub(super) user_id: Option<String>,
    pub(super) team_id: Option<String>,
    pub(super) metadata: Option<BTreeMap<String, JsonData>>,
}
