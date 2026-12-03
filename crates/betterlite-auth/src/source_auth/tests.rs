#![cfg(test)]

use rstest::rstest;

use super::{billed_auth, scoped_source_auth, source_identity, with_explicit_grants_only};
use crate::resolved_key::auth::{AuthInput, ParentOtelSpan, UserAPIKeyAuth};

#[rstest]
#[case::user(true)]
#[case::team(false)]
fn source_carries_only_source_fields(#[case] carry: bool) {
    let mut auth = UserAPIKeyAuth::construct(AuthInput::Dict(serde_json::from_str(
        r#"{"user_id":"human","team_id":"old","org_id":"home","api_key":"secret","user_role":"proxy_admin","spend":12,"rpm_limit":10,"object_permission_id":"own","access_group_ids":["group"]}"#,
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
