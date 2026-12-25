use std::collections::BTreeMap;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_enums::special_proxy_strings::UI_TEAM_ID;
use secrecy::SecretString;

use crate::key_create::tests::support::caller_with_role;
use betterlite_server_management::key_create_caller::CreateCaller;

fn test_auth(fields: &[(&str, JsonData)]) -> UserAPIKeyAuth {
    let map: BTreeMap<String, JsonData> = fields
        .iter()
        .map(|(name, value)| ((*name).to_owned(), value.clone()))
        .collect();
    UserAPIKeyAuth::construct(AuthInput::Dict(map)).expect("an auth")
}

#[test]
fn from_auth_reads_the_caller_fields() {
    let auth = test_auth(&[
        ("user_id", JsonData::String("user-9".to_owned())),
        ("team_id", JsonData::String("team-9".to_owned())),
        ("is_session_token", JsonData::Bool(true)),
    ]);
    let caller = CreateCaller::from_auth(&auth).expect("a caller");
    assert_eq!(caller.user_id.as_deref(), Some("user-9"));
    assert_eq!(caller.team_id.as_deref(), Some("team-9"));
    assert!(caller.is_session_token);
}

#[test]
fn is_proxy_admin_reads_the_role_text() {
    assert!(caller_with_role(Some(UserRole::ProxyAdmin)).is_proxy_admin());
    assert!(!caller_with_role(Some(UserRole::ProxyAdminViewer)).is_proxy_admin());
}

#[test]
fn is_ui_session_token_reads_the_dashboard_team() {
    let mut caller = caller_with_role(None);
    caller.team_id = Some(UI_TEAM_ID.to_owned());
    assert!(caller.is_ui_session_token());
    caller.team_id = Some("team-x".to_owned());
    assert!(!caller.is_ui_session_token());
}

#[test]
fn key_event_caller_carries_the_identity_and_token() {
    let mut caller = caller_with_role(None);
    caller.token = Some(SecretString::from("sk-event".to_owned()));
    let event_caller = caller.key_event_caller();
    assert_eq!(event_caller.identity.user_id.as_deref(), Some("caller"));
    let token = event_caller.token.expect("the event token");
    assert_eq!(secrecy::ExposeSecret::expose_secret(&token), "sk-event");
}
