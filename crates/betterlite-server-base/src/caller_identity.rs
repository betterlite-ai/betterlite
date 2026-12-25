use betterlite_auth::auth_identity::records::Principal;
use betterlite_auth::auth_identity::roles::Role;
use secrecy::SecretString;
use serde::Deserialize;

use crate::audit_events::identity::CallerIdentity;

pub const PROXY_ADMIN_ROLE: &str = "proxy_admin";
const PROXY_ADMIN_VIEWER_ROLE: &str = "proxy_admin_viewer";
const ORG_ADMIN_ROLE: &str = "org_admin";
const INTERNAL_USER_ROLE: &str = "internal_user";

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Identity {
    pub user_id: Option<String>,
    pub user_role: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct KeyIdentityView {
    user_id: Option<String>,
    user_role: Option<String>,
    #[serde(rename = "api_key")]
    hashed_api_key: Option<String>,
}

// the identity LiteLLM reads off user_api_key_dict, from the caller's key or its user record
pub fn caller_identity(principal: &Principal) -> Result<Identity, serde_json::Error> {
    let view = key_identity(principal)?;
    let key_user_id = view.as_ref().and_then(|key| key.user_id.clone());
    let user_id = key_user_id.or_else(|| principal.user.as_ref().map(|user| user.id.clone()));
    let user_role = view
        .as_ref()
        .and_then(|key| key.user_role.clone())
        .unwrap_or_else(|| fallback_role(&principal.roles).to_owned());
    Ok(Identity {
        user_id,
        user_role: Some(user_role),
    })
}

// the caller the audit row records, from the same key view: its user_id and hashed api_key
pub fn audit_identity(principal: &Principal) -> Result<CallerIdentity, serde_json::Error> {
    let key = key_identity(principal)?.unwrap_or_default();
    Ok(CallerIdentity {
        user_id: key.user_id,
        api_key: key.hashed_api_key.map(SecretString::from),
        metadata: None,
        team_metadata: None,
    })
}

fn key_identity(principal: &Principal) -> Result<Option<KeyIdentityView>, serde_json::Error> {
    let Some(key) = principal.source_key.0.as_ref() else {
        return Ok(None);
    };
    serde_json::from_value(serde_json::to_value(key)?).map(Some)
}

fn fallback_role(roles: &[Role]) -> &'static str {
    if roles.contains(&Role::PlatformAdmin) {
        PROXY_ADMIN_ROLE
    } else if roles.contains(&Role::PlatformViewer) {
        PROXY_ADMIN_VIEWER_ROLE
    } else if roles.contains(&Role::OrgAdmin) {
        ORG_ADMIN_ROLE
    } else {
        INTERNAL_USER_ROLE
    }
}

mod tests;
