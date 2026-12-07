#![cfg(test)]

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
