use betterlite_auth::jwt_claims::TypedValue;
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    // user_api_key_auth_from_result over the scripted builder result
    #[default]
    AuthorizeResult,
    // authenticate_jwt then _resolve_claim_identity over the scripted claims and readers
    ResolveIdentity,
}

// The litellm_jwtauth fields the claim identity reads, as the helper case configures them.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct HandlerSettings {
    #[serde(default)]
    pub(crate) user_id_jwt_field: Option<String>,
    #[serde(default)]
    pub(crate) user_email_jwt_field: Option<String>,
    #[serde(default)]
    pub(crate) user_allowed_email_domain: Option<String>,
}

// The JWTAuthBuilderResult fields the task owns, as one scripted authorize result.
#[derive(Debug, Deserialize)]
pub(crate) struct Input {
    pub(crate) token: String,
    pub(crate) is_proxy_admin: bool,
    pub(crate) claims: TypedValue,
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
    #[serde(default)]
    pub(crate) mode: Mode,
    #[serde(default)]
    pub(crate) settings: HandlerSettings,
}
