use serde::Deserialize;
use serde_json::Value;

// The JWTAuthBuilderResult fields the task owns, as one scripted authorize result.
#[derive(Debug, Deserialize)]
pub(crate) struct Input {
    pub(crate) token: String,
    pub(crate) is_proxy_admin: bool,
    pub(crate) claims: Value,
    #[serde(default)]
    pub(crate) team_id: Option<String>,
    #[serde(default)]
    pub(crate) user_id: Option<String>,
    #[serde(default)]
    pub(crate) user_email: Option<String>,
    #[serde(default)]
    pub(crate) org_id: Option<String>,
    #[serde(default)]
    pub(crate) end_user_id: Option<String>,
    #[serde(default)]
    pub(crate) agent_id: Option<String>,
}
