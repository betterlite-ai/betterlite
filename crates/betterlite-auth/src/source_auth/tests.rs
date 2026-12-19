#![cfg(test)]

use rstest::rstest;
use std::collections::BTreeMap;

use super::{
    ManagedPolicy, billed_auth, scoped_source_auth, source_identity, with_explicit_grants_only,
};
use crate::resolved_key::auth::{AuthInput, ParentOtelSpan, UserAPIKeyAuth};

#[rstest]
#[case::user(true)]
#[case::team(false)]
fn source_carries_only_source_fields(#[case] carry: bool) {
    let mut auth = UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(
        r#"{"user_id":"human","team_id":"old","org_id":"home","api_key":"secret","user_role":"proxy_admin","spend":12,"team_spend":7,"team_blocked":true,"team_models":["model"],"key_name":"secret-name","key_alias":"secret-alias","agent_id":"agent","project_id":"project","created_by":"creator","updated_by":"updater","rotation_interval":"30d","end_user_id":"end","rpm_limit":10,"object_permission_id":"own","object_permission":{"object_permission_id":"own","mcp_servers":["server"]},"access_group_ids":["group"]}"#,
    ).unwrap())).unwrap();
    auth.extra.requires_fresh_policy = true;
    auth.extra.mcp_access.mcp_admitted_user_subject = true;
    auth.extra.mcp_access.mcp_explicit_grants_only = true;
    auth.extra.parent_otel_span = Some(ParentOtelSpan::Opaque);
    let scoped = scoped_source_auth(&auth, Some("team"), Some("org"), carry);
    let mut expected = UserAPIKeyAuth::construct(AuthInput::Dict(
        serde_json::from_str(r#"{"user_id":"human","team_id":"team","org_id":"org"}"#).unwrap(),
    ))
    .unwrap();
    if carry {
        expected.view.token.object_permission_id = Some("own".to_owned());
        expected.view.token.object_permission = auth.view.token.object_permission;
        expected.view.token.access_group_ids = Some(vec!["group".to_owned()]);
    }
    let mut serializable = scoped.clone();
    serializable.extra.parent_otel_span = None;
    assert_eq!(
        serde_json::to_string(&serializable).unwrap(),
        serde_json::to_string(&expected).unwrap()
    );
    assert!(matches!(
        scoped.extra.parent_otel_span,
        Some(ParentOtelSpan::Opaque)
    ));
    assert!(scoped.extra.requires_fresh_policy);
    assert!(scoped.extra.mcp_access.mcp_explicit_grants_only);
    assert!(!scoped.extra.mcp_access.mcp_admitted_user_subject);
}

#[test]
fn billing_changes_only_team_and_org() {
    let auth = UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(
        r#"{"user_id":"human","team_id":"old","org_id":"home","api_key":"secret","user_role":"proxy_admin","spend":12}"#,
    ).unwrap())).unwrap();
    let billed = billed_auth(&auth, "new", None);
    assert_eq!(source_identity(&billed).team_id, Some("new"));
    assert_eq!(source_identity(&billed).org_id, None);
    let restored = billed_auth(&billed, "old", Some("home"));
    assert_eq!(
        serde_json::to_string(&restored).unwrap(),
        serde_json::to_string(&auth).unwrap()
    );
    assert!(!source_identity(&auth).mcp_explicit_grants_only);
    assert!(source_identity(&with_explicit_grants_only(auth)).mcp_explicit_grants_only);
}

#[test]
fn toolset_pin_is_trusted_only_and_preserved_for_billing() {
    let mut auth = UserAPIKeyAuth::construct(AuthInput::Dict(
        serde_json::from_str(r#"{"mcp_toolset_id":"untrusted"}"#).unwrap(),
    ))
    .unwrap();
    assert_eq!(source_identity(&auth).mcp_toolset_id, None);
    auth.extra.mcp_toolset_id = Some("trusted".to_owned());
    assert_eq!(source_identity(&auth).mcp_toolset_id, Some("trusted"));
    assert_eq!(
        source_identity(&billed_auth(&auth, "team", None)).mcp_toolset_id,
        Some("trusted")
    );
    assert_eq!(
        source_identity(&scoped_source_auth(&auth, None, None, true)).mcp_toolset_id,
        None
    );
}

#[rstest]
#[case::absent("null", None)]
#[case::autonomous(r#"{"agent_id":"agent","mode":"autonomous","user_id":"human"}"#, Some((true, Some("human"))))]
#[case::delegated(r#"{"agent_id":"agent","mode":"delegated"}"#, Some((false, None)))]
fn context_and_identity_views(
    #[case] context: &str,
    #[case] expected: Option<(bool, Option<&str>)>,
) {
    use super::managed_context;
    use crate::managed_admission::managed_token;
    let fields = serde_json::from_str(r#"{"agent_id":"agent","user_id":"human","team_id":"team","org_id":"org","end_user_id":"end"}"#).unwrap();
    let auth = managed_token(fields, serde_json::from_str(context).unwrap()).unwrap();
    let identity = source_identity(&auth);
    assert_eq!(identity.user_id, Some("human"));
    assert_eq!(identity.agent_id, Some("agent"));
    assert_eq!(identity.end_user_id, Some("end"));
    assert_eq!(identity.team_id, Some("team"));
    assert_eq!(identity.org_id, Some("org"));
    assert_eq!(identity.has_managed_agent_policy, ManagedPolicy::Absent);
    assert!(!identity.requires_fresh_policy);
    assert_eq!(
        managed_context(&auth).map(|view| (view.autonomous, view.user_id)),
        expected
    );
}

#[test]
fn fixture_constructs_a_trusted_subject_without_a_setter() {
    use super::fixtures::admitted_subject;
    use crate::admitted_key::key_identity;
    let source = admitted_subject(BTreeMap::new(), Some("tools".to_owned()), true).unwrap();
    assert!(key_identity(&source).mcp_admitted_user_subject);
    assert!(source_identity(&source).requires_fresh_policy);
    assert_eq!(source_identity(&source).mcp_toolset_id, Some("tools"));
}

#[test]
fn reads_session_and_virtual_key() {
    use crate::admitted_user::with_session_resource_server_id;
    use crate::master_key_admin::master_key_admin_auth;
    use betterlite_models::key_digest::hashing::hash_token;
    use secrecy::SecretString;
    let plain = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap();
    assert!(!source_identity(&plain).via_virtual_key);
    assert_eq!(source_identity(&plain).mcp_session_resource_server_id, None);
    let secret = SecretString::from("test-master");
    let admin = master_key_admin_auth(&hash_token("test-master"), Some(&secret), "test-admin")
        .unwrap()
        .unwrap();
    let scoped = with_session_resource_server_id(admin, Some("test-resource".to_owned()));
    let identity = source_identity(&scoped);
    assert!(identity.via_virtual_key);
    assert_eq!(
        identity.mcp_session_resource_server_id,
        Some("test-resource")
    );
}
