use serde::Deserialize;

// _types.py BlockTeamRequest; the pydantic base ignores unknown fields
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BlockTeamRequest {
    pub team_id: String,
}
