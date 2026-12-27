#![cfg(test)]

use betterlite_auth::auth_identity::records::UserIdentity;
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};

use super::testing::{HASHED_KEY, caller_through_key_stage};

#[test]
fn key_context_fills_the_key_user() {
    let principal = caller_through_key_stage(
        r#"{"key_name":"key-name","key_alias":"alias-1","user_id":"u1","user_email":"u1@example.com","team_id":"t1"}"#,
    )
    .principal;
    assert_eq!(
        principal.user,
        Some(UserIdentity {
            id: "u1".to_owned(),
            external_id: None,
            user_name: None,
            email: Some("u1@example.com".to_owned()),
            display_name: None,
        })
    );
    assert_eq!(principal.subject, "u1");
    assert_eq!(principal.principal_type, PrincipalType::Human);
    assert_eq!(principal.auth_method, AuthMethod::ApiKey);
    assert!(principal.issuer.is_none());
    assert!(principal.scopes.is_empty());
    assert_eq!(principal.credential_ref.key_id, None);
    assert_eq!(
        principal.credential_ref.token_id.as_deref(),
        Some(HASHED_KEY)
    );
    assert_eq!(principal.teams.len(), 1);
    assert_eq!(principal.teams[0].id, "t1");
}
