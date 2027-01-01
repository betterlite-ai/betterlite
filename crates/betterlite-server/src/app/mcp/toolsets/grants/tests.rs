#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::admitted_user::TeamLimits as _;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::source_auth::fixtures::admitted_subject;
use betterlite_config::loader::ConfigLoader;
use betterlite_server_mcp::mcp_toolsets_and_sessions::ports::GrantedToolsetIds as _;
use rstest::rstest;

use super::Grants;
use crate::routes::tests::{ReplicaPair, empty_config, state_over};

pub(super) const FIXTURES: &str = r#"
INSERT INTO "LiteLLM_ObjectPermissionTable" (object_permission_id, mcp_toolsets)
VALUES ('own', ARRAY['personal']), ('team', ARRAY['shared']), ('other', ARRAY['hidden']),
       ('over-budget', ARRAY['restricted']);
INSERT INTO "LiteLLM_TeamTable" (team_id, object_permission_id, members_with_roles, max_budget, spend)
VALUES ('current', 'team', '[{"user_id":"alice","role":"user"}]', NULL, 0),
       ('former', 'other', '[{"user_id":"bob","role":"user"}]', NULL, 0),
       ('litellm-dashboard', 'other', '[{"user_id":"alice","role":"user"}]', NULL, 0),
       ('limited', 'over-budget', '[{"user_id":"alice","role":"user"}]', 1, 2);
INSERT INTO "LiteLLM_TeamTable" (team_id, object_permission_id, members_with_roles, metadata)
VALUES ('invalid', 'other', '[{"user_id":"alice","role":"user"}]', '{"mcp_rpm_limit":{"files":"bad"}}');
INSERT INTO "LiteLLM_UserTable" (user_id, object_permission_id, teams)
VALUES ('alice', 'own', ARRAY['missing','current','invalid','former','limited','litellm-dashboard']);
"#;

pub(super) fn key(json: &str) -> UserAPIKeyAuth {
    let fields = serde_json::from_str(json).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

#[rstest]
#[case::unscoped(r#"{"team_id":"current"}"#, &["shared"])]
#[case::own_by_id(r#"{"team_id":"current","object_permission_id":"own"}"#, &["personal"])]
#[case::missing_own(r#"{"team_id":"current","object_permission_id":"missing"}"#, &[])]
#[case::other_scope(r#"{"team_id":"current","object_permission":{"object_permission_id":"p","mcp_servers":["only"]}}"#, &[])]
#[case::empty_scope(r#"{"team_id":"current","object_permission":{"object_permission_id":"p","mcp_toolsets":[]}}"#, &["shared"])]
#[case::embedded(r#"{"object_permission":{"object_permission_id":"p","mcp_toolsets":["a","a","b"]}}"#, &["a","b"])]
#[case::missing_team(r#"{"team_id":"missing"}"#, &[])]
#[case::no_grants("{}", &[])]
#[tokio::test]
async fn key_scope_controls_inheritance(#[case] json: &str, #[case] expected: &[&str]) {
    let pair = ReplicaPair::open().await;
    pair.seed(FIXTURES).await;
    let grants = Grants::new(&state_over(&empty_config(), Some(pair.stores.clone())));
    let ids = grants.granted_toolset_ids(&key(json)).await;
    assert_eq!(
        ids,
        expected
            .iter()
            .map(|id| (*id).to_owned())
            .collect::<BTreeSet<_>>()
    );
    pair.close().await;
}

#[tokio::test]
async fn keyless_access_uses_live_team_membership_and_user_grants() {
    let pair = ReplicaPair::open().await;
    pair.seed(FIXTURES).await;
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {require_key_mcp_access_defined: true}")
    .unwrap();
    let grants = Grants::new(&state_over(&config, Some(pair.stores.clone())));
    let virtual_key = key(r#"{"user_id":"alice","team_id":"current"}"#);
    assert!(grants.granted_toolset_ids(&virtual_key).await.is_empty());
    let session = key(r#"{"user_id":"alice","team_id":"litellm-dashboard"}"#);
    assert_eq!(
        grants.granted_toolset_ids(&session).await,
        BTreeSet::from([String::from("personal"), String::from("shared")])
    );
    let subject = admitted_subject(
        serde_json::from_str(r#"{"user_id":"alice","object_permission_id":"other"}"#).unwrap(),
        None,
        true,
    )
    .unwrap();
    assert_eq!(
        grants.granted_toolset_ids(&subject).await,
        BTreeSet::from([String::from("hidden"), String::from("shared")])
    );
    pair.close().await;
}

#[tokio::test]
async fn dashboard_reload_skips_deactivated_or_missing_users() {
    let pair = ReplicaPair::open().await;
    pair.seed(FIXTURES).await;
    pair.seed(r#"UPDATE "LiteLLM_UserTable" SET teams = ARRAY['former'], metadata = '{"scim_active":false}' WHERE user_id = 'alice'"#).await;
    let grants = Grants::new(&state_over(&empty_config(), Some(pair.stores.clone())));
    let inactive = key(r#"{"user_id":"alice","team_id":"litellm-dashboard"}"#);
    assert!(grants.granted_toolset_ids(&inactive).await.is_empty());
    let missing =
        key(r#"{"user_id":"unknown","team_id":"litellm-dashboard","object_permission_id":"own"}"#);
    assert_eq!(
        grants.granted_toolset_ids(&missing).await,
        BTreeSet::from([String::from("personal")])
    );
    pair.close().await;
}

#[tokio::test]
async fn dashboard_reload_keeps_eligible_teams_on_missing_personal_context() {
    let pair = ReplicaPair::open().await;
    pair.seed(FIXTURES).await;
    pair.seed(r#"UPDATE "LiteLLM_UserTable" SET metadata = '{"scim_active":false}' WHERE user_id = 'alice'"#).await;
    let grants = Grants::new(&state_over(&empty_config(), Some(pair.stores.clone())));
    let session = key(r#"{"user_id":"alice","team_id":"litellm-dashboard"}"#);
    assert_eq!(
        grants.granted_toolset_ids(&session).await,
        BTreeSet::from([String::from("shared")])
    );
    pair.close().await;
}

#[tokio::test]
async fn reload_reads_rpm_for_the_granting_team() {
    let pair = ReplicaPair::open().await;
    pair.seed(FIXTURES).await;
    pair.seed(r#"
        INSERT INTO "LiteLLM_MCPToolsetTable" (toolset_id, toolset_name, tools)
        VALUES ('shared','files','[{"server_id":"files","tool_name":"read"}]');
        UPDATE "LiteLLM_TeamTable" SET metadata = '{"mcp_rpm_limit":{"files":12}}' WHERE team_id = 'current';
    "#).await;
    let grants = Grants::new(&state_over(&empty_config(), Some(pair.stores.clone())));
    let input = grants.inputs().await.unwrap();
    let models = input.models();
    let policy = &input.policy(&models);
    assert!(policy.server_rows().is_some());
    let subject = admitted_subject(
        serde_json::from_str(r#"{"user_id":"alice"}"#).unwrap(),
        None,
        false,
    )
    .unwrap();
    let limits = input
        .callers
        .sources
        .team_rpm_limits(&subject)
        .await
        .unwrap();
    assert_eq!(
        limits,
        BTreeMap::from([(
            "current".to_owned(),
            BTreeMap::from([("files".to_owned(), 12_i64)])
        )])
    );
    pair.close().await;
}
