use betterlite_config::sections::settings::JsonValue;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

// LiteLLM's UpdatePublicModelGroupsRequest forbids unknown fields; a missing list is a 422
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdatePublicModelGroupsRequest {
    pub model_groups: Vec<String>,
}

// LiteLLM's UpdateUsefulLinksRequest leaves unknown fields alone
#[derive(Debug, Clone, Deserialize)]
pub struct UpdateUsefulLinksRequest {
    pub useful_links: IndexMap<String, UsefulLinkValue>,
}

// dict[str, str | dict[str, Any]]: a bare string is a URL, an object is kept exactly as written
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum UsefulLinkValue {
    Url(String),
    Entry(IndexMap<String, JsonValue>),
}
