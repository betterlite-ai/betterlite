use serde::{Deserialize, Serialize};

// NewModelGroupRequest: the POST /access_group/new body; both selection lists default to null.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct NewModelGroupRequest {
    pub access_group: String,
    #[serde(default)]
    pub model_names: Option<Vec<String>>,
    #[serde(default)]
    pub model_ids: Option<Vec<String>>,
}

// NewModelGroupResponse: the create and update answer, echoing both selection lists exactly as sent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewModelGroupResponse {
    pub access_group: String,
    pub model_names: Option<Vec<String>>,
    pub model_ids: Option<Vec<String>>,
    pub models_updated: usize,
}

// UpdateModelGroupRequest: the PUT body; the group name is the path parameter.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub struct UpdateModelGroupRequest {
    #[serde(default)]
    pub model_names: Option<Vec<String>>,
    #[serde(default)]
    pub model_ids: Option<Vec<String>>,
}

// DeleteModelGroupResponse: the DELETE answer, 200 with a message rather than 204.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteModelGroupResponse {
    pub access_group: String,
    pub models_updated: usize,
    pub message: String,
}
