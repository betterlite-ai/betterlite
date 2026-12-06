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
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct AuditKeyView {
    user_id: Option<String>,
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

// the caller the audit row records, from the key: its user_id and hashed api_key
pub fn audit_identity(principal: &Principal) -> Result<CallerIdentity, serde_json::Error> {
    let Some(key) = principal.source_key.0.as_ref() else {
        return Ok(CallerIdentity::default());
    };
    let view: AuditKeyView = serde_json::from_value(serde_json::to_value(key)?)?;
    Ok(CallerIdentity {
        user_id: view.user_id,
        api_key: view.hashed_api_key.map(SecretString::from),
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use betterlite_auth::auth_identity::records::{
        CredentialRef, NetworkContext, Principal, SourceKey,
    };
    use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
    use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
    use betterlite_db::budget_permission_rows::JsonData;

    use super::audit_identity;

    fn principal(source_key: SourceKey) -> Principal {
        Principal {
            principal_type: PrincipalType::Human,
            subject: "key-owner".to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key,
        }
    }

    #[test]
    fn audit_identity_takes_the_keys_user_id_and_api_key() {
        let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
        fields.insert("user_id".to_owned(), JsonData::String("u9".to_owned()));
        fields.insert(
            "api_key".to_owned(),
            JsonData::String("sk-hashed".to_owned()),
        );
        let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the key builds");
        let caller = principal(SourceKey(Some(key)));
        let identity = audit_identity(&caller).expect("the caller identity");
        assert_eq!(identity.user_id.as_deref(), Some("u9"));
        assert!(identity.api_key.is_some());
    }

    #[test]
    fn a_keyless_caller_has_no_audit_identity() {
        let caller = principal(SourceKey(None));
        let identity = audit_identity(&caller).expect("the caller identity");
        assert!(identity.user_id.is_none());
        assert!(identity.api_key.is_none());
    }
}
