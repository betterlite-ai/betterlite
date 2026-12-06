use serde::Deserialize;

// _types.py TeamModelAddRequest and TeamModelDeleteRequest carry the same two required fields
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct TeamModelsRequest {
    pub team_id: String,
    pub models: Vec<String>,
}
