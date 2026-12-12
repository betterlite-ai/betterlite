use betterlite_auth::jwt_claims::TypedValue;
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Mode {
    // authenticate_jwt, authorize_jwt and user_api_key_auth_from_result through the production backend
    #[default]
    Compose,
    // authenticate_jwt then _resolve_claim_identity over the scripted claims and readers
    ResolveIdentity,
}

// The litellm_jwtauth fields the claim identity reads, as the helper case configures them.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct HandlerSettings {
    #[serde(default, rename = "user_id_jwt_field")]
    pub(crate) id_jwt_field: Option<String>,
    #[serde(default, rename = "user_email_jwt_field")]
    pub(crate) email_jwt_field: Option<String>,
    #[serde(default, rename = "user_allowed_email_domain")]
    pub(crate) allowed_email_domain: Option<String>,
}

// The verified claims and handler settings both adapters compose from.
#[derive(Debug, Deserialize)]
pub(crate) struct Input {
    pub(crate) token: String,
    pub(crate) claims: TypedValue,
    #[serde(default)]
    pub(crate) mode: Mode,
    #[serde(default)]
    pub(crate) settings: HandlerSettings,
}
