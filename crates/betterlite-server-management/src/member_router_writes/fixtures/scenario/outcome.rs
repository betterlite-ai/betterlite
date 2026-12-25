use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

// what the policy granted: the identity, the selected tiers and the normalized classifier settings
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GrantView {
    pub team_id: String,
    pub model_id: Option<String>,
    pub public_name: String,
    pub default_model: Option<String>,
    pub actor_user_id: Option<String>,
    pub tiers: BTreeMap<String, Vec<String>>,
    pub classifier_type: String,
    pub semantic_keyword_matching: bool,
}

// the HTTPException shape a refusal becomes: status and detail, with the ProxyException fields when it is one
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorView {
    pub status: u16,
    pub message: String,
    pub error_type: Option<String>,
    pub param: Option<String>,
    pub code: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum Outcome {
    Ok { grant: GrantView },
    Failed { error: ErrorView },
}
