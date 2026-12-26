#![cfg(test)]

use crate as auth;
use crate::jwt_provisioning::objects::Objects;
use secrecy::ExposeSecret as _;
#[path = "tests/fixtures/scenario.rs"]
mod fixtures;
use fixtures::Scenario;

#[tokio::test]
async fn header_outside_claims_403() {
    let mut scene = Scenario::default();
    scene.header("outside");
    let error = scene.run().await.unwrap_err().into_proxy_exception();
    assert_eq!(
        (&*error.code, &*error.error_type, error.param.as_deref()),
        ("403", "auth_error", Some("None"))
    );
    assert!(scene.events().is_empty());
}

#[tokio::test]
async fn provisional_team_no_upsert() {
    let mut scene = Scenario::default();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.settings.teams.team_id_upsert = true;
    scene.input.provisioning = Some(false);
    scene.header("missing");
    assert_eq!(
        scene.run().await.unwrap_err().into_proxy_exception().code,
        "403"
    );
    assert!(
        !scene
            .events()
            .iter()
            .any(|event| event.starts_with("create"))
    );
}

#[tokio::test]
async fn db_member_header() {
    let mut scene = Scenario::default();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.claims(r#"{"teams":["a"]}"#);
    scene.header("db");
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("db")
    );
}

#[tokio::test]
async fn fallback_passthrough_recheck() {
    let mut scene = Scenario::default();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.protected_route();
    assert_eq!(
        scene.run().await.unwrap_err().into_proxy_exception().code,
        "403"
    );
    assert!(scene.events().contains(&String::from("identity:false")));
}

#[tokio::test]
async fn rbac_no_object() {
    let mut scene = Scenario::default();
    scene.input.identity.user_id = None;
    scene.world.user = None;
    scene.enforce_rbac = true;
    assert_eq!(
        scene.run().await.unwrap_err().into_proxy_exception().code,
        "403"
    );
    scene.enforce_rbac = false;
    assert!(scene.run().await.unwrap().team.team_id.is_none());
}

#[tokio::test]
async fn managed_grant_team_403() {
    let mut scene = Scenario::default();
    scene.managed();
    scene.world.grant = Some(String::from("a"));
    scene.request.route = String::from("/team/delete");
    let error = scene.run().await.unwrap_err().into_proxy_exception();
    assert_eq!(error.code, "403");
    assert!(
        error
            .message
            .contains("The granting team is not allowed to access this route")
    );
    assert!(
        !scene
            .events()
            .iter()
            .any(|event| event.starts_with("identity"))
    );
}

#[tokio::test]
async fn default_is_not_claim() {
    let mut scene = Scenario::default();
    scene.claim_settings.team_id_default = Some(String::from("a"));
    scene.settings.routing.fallback_to_db_teams = true;
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("db")
    );
}

#[tokio::test]
async fn alias_blocks_db_fallback() {
    let mut scene = Scenario::default();
    scene.claims(r#"{"alias":"alias-a"}"#);
    scene.settings.routing.fallback_to_db_teams = true;
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("a")
    );
}

#[tokio::test]
async fn rbac_blocks_header_fallback() {
    let mut scene = Scenario::default();
    scene.input.team.team_id = Some(String::from("a"));
    scene.settings.routing.fallback_to_db_teams = true;
    scene.header("db");
    assert_eq!(
        scene.run().await.unwrap_err().into_proxy_exception().code,
        "403"
    );
}

#[tokio::test]
async fn provisional_http_error_translation() {
    let mut scene = Scenario::default();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.settings.teams.team_id_upsert = true;
    scene.input.provisioning = Some(false);
    scene.header("db");
    scene.world.fail_second_read = true;
    let error = scene.run().await.unwrap_err().into_proxy_exception();
    assert_eq!(error.code, "403");
    assert!(error.message.contains("memberships"));
}

#[tokio::test]
async fn header_nonhttp_error_propagates() {
    let mut scene = Scenario::default();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.header("db");
    scene.world.cache_failure_after = Some(1);
    assert_eq!(
        scene.run().await.unwrap_err().into_proxy_exception().code,
        "401"
    );
}

#[tokio::test]
async fn specific_then_model_team() {
    let mut scene = Scenario::default();
    scene.settings.routing.team_claim_fallback = true;
    scene.claims(r#"{"team":"missing","teams":["a","b"]}"#);
    scene.request.requested_model = Some(String::from("wanted"));
    scene.world.teams.insert(
        String::from("a"),
        serde_json::from_str(r#"{"team_id":"a","models":["other"]}"#).unwrap(),
    );
    scene.world.teams.insert(
        String::from("b"),
        serde_json::from_str(r#"{"team_id":"b","models":["wanted"]}"#).unwrap(),
    );
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("b")
    );
    assert_eq!(
        scene.events().first().map(String::as_str),
        Some("read:missing:false")
    );
}

#[tokio::test]
async fn rbac_passthrough_loads_team() {
    let mut scene = Scenario::default();
    scene.input.team.team_id = Some(String::from("a"));
    scene.protected_route();
    scene.request.method = Some(String::from("post"));
    assert_eq!(
        scene.run().await.unwrap_err().into_proxy_exception().code,
        "403"
    );
    assert_eq!(scene.events(), ["read:a:false"]);
}

#[tokio::test]
async fn managed_claim_scope() {
    let mut scene = Scenario::default();
    scene.managed();
    scene.claims(r#"{"teams":["b","a"]}"#);
    scene.run().await.unwrap();
    let call = scene
        .world
        .delegations
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    let ids: Vec<&str> = call
        .allowed_team_ids
        .as_ref()
        .unwrap()
        .iter()
        .map(String::as_str)
        .collect();
    assert_eq!(ids, ["a", "b"]);
    assert_eq!(call.selected_team.as_deref(), Some("a"));
}

#[tokio::test]
async fn managed_alias_scope() {
    let mut scene = Scenario::default();
    scene.managed();
    scene.claims(r#"{"alias":"alias-a"}"#);
    scene.run().await.unwrap();
    let call = scene
        .world
        .delegations
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert_eq!(
        call.allowed_team_ids
            .as_ref()
            .unwrap()
            .iter()
            .next()
            .map(String::as_str),
        Some("a")
    );
    assert!(!call.explicit_team);
    assert_eq!(
        (call.user_id.as_deref(), call.agent_id.as_str()),
        (Some("human"), "agent")
    );
}

#[tokio::test]
async fn managed_fallback_unscoped() {
    let mut scene = Scenario::default();
    scene.managed();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.claims(r#"{"teams":["a"]}"#);
    scene.header("a");
    scene.run().await.unwrap();
    let call = scene
        .world
        .delegations
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .clone();
    assert!(call.allowed_team_ids.is_none());
    assert!(call.explicit_team);
}

#[tokio::test]
async fn changed_grant_db_only() {
    let mut scene = Scenario::default();
    scene.managed();
    scene.world.grant = Some(String::from("b"));
    scene.claims(r#"{"team":"a"}"#);
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("b")
    );
    assert!(scene.events().contains(&String::from("read:b:true")));
}

#[tokio::test]
async fn passthrough_before_get_objects() {
    let mut scene = Scenario::default();
    scene.claims(r#"{"team":"a"}"#);
    scene.protected_route();
    scene.run().await.unwrap_err();
    assert!(
        !scene
            .events()
            .iter()
            .any(|event| event.starts_with("identity"))
    );
}

#[tokio::test]
async fn managed_skips_provisioning() {
    let mut scene = Scenario::default();
    scene.managed();
    scene.input.provisioning = Some(true);
    scene.settings.sync.sync_user_role_and_teams = true;
    scene.run().await.unwrap();
    assert!(scene.events().contains(&String::from("identity:false")));
    assert!(
        !scene
            .events()
            .iter()
            .any(|event| event.starts_with("map") || event.starts_with("sync"))
    );
}

#[tokio::test]
async fn sync_before_fallback() {
    let mut scene = Scenario::default();
    scene.input.provisioning = Some(false);
    scene.settings.sync.sync_user_role_and_teams = true;
    let result = scene.run().await.unwrap();
    assert!(result.team.team_id.is_none());
    assert!(scene.events().contains(&String::from("sync:teams")));
}

#[tokio::test]
async fn alias_org_and_effective_user() {
    let mut scene = Scenario::default();
    scene.claims(r#"{"org_alias":"org-name"}"#);
    let result = scene.run().await.unwrap();
    assert_eq!(result.org_id.as_deref(), Some("org"));
    assert_eq!(
        result.objects.effective_user_id.as_deref(),
        Some("canonical")
    );
    assert_eq!(result.token.expose_secret(), "verified-token");
    assert_eq!(result.end_user_id.as_deref(), Some("end"));
    assert!(result.objects.end_user.is_some());
    assert_eq!(result.claims, scene.input.claims);
}

#[tokio::test]
async fn single_team_fallback() {
    let scene = Scenario::default();
    let result = scene.run().await.unwrap();
    assert_eq!(result.team.team_id.as_deref(), Some("db"));
    assert_eq!(result.objects.membership.unwrap().user_id, "canonical");
}

#[tokio::test]
async fn provisional_route_denial() {
    let mut scene = Scenario::default();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.header("db");
    scene.request.route = String::from("/team/delete");
    let error = scene.run().await.unwrap_err().into_proxy_exception();
    assert_eq!(
        (error.code.as_str(), error.param.as_deref()),
        ("403", Some("None"))
    );
    assert!(error.message.contains(
        "Team 'db' (from x-litellm-team-id header) is not allowed to access route '/team/delete'."
    ));
}

#[tokio::test]
async fn mapping_after_membership_check() {
    let mut scene = Scenario::default();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.input.provisioning = Some(true);
    scene.header("a");
    scene.run().await.unwrap_err();
    assert!(!scene.events().iter().any(|event| event.starts_with("map")));
    scene.header("db");
    scene.run().await.unwrap();
    assert!(scene.events().contains(&String::from("map:db")));
}

#[tokio::test]
async fn final_user_admin_nonmanaged() {
    let mut scene = Scenario::default();
    scene.world.user.as_mut().unwrap().user_role = Some(String::from("proxy_admin"));
    assert!(scene.run().await.unwrap().is_proxy_admin);
    scene.managed();
    let delegated = scene.run().await.unwrap();
    assert!(!delegated.is_proxy_admin);
    assert_eq!(delegated.managed.unwrap().agent_id, "agent");
}

#[tokio::test]
async fn database_email_precedence() {
    let mut scene = Scenario::default();
    assert_eq!(
        scene.run().await.unwrap().user_email.as_deref(),
        Some("db@example.org")
    );
    scene.world.user.as_mut().unwrap().user_email = Some(String::new());
    assert_eq!(
        scene.run().await.unwrap().user_email.as_deref(),
        Some("claim@example.org")
    );
}

#[path = "tests/fixtures/postgres.rs"]
mod postgres;

#[tokio::test]
async fn late_denial_preserves_prior_writes() {
    use betterlite_config::sections::jwt_settings::records::{RoleMap, UserRole};
    let (fixture, pool) = postgres::database().await;
    let mut scene = Scenario::default();
    scene.world.pool = Some(pool.clone());
    scene.settings.routing.fallback_to_db_teams = true;
    scene.settings.sync.sync_user_role_and_teams = true;
    scene.settings.rbac.roles_jwt_field = Some(String::from("roles"));
    scene.settings.sync.jwt_litellm_role_map = Some(vec![RoleMap {
        jwt_role: String::from("admin"),
        litellm_role: UserRole::ProxyAdmin,
    }]);
    scene.input.provisioning = Some(true);
    scene.claims(r#"{"roles":["admin"]}"#);
    scene.header("db");
    scene.request.route = String::from("/team/delete");
    assert_eq!(
        scene.run().await.unwrap_err().into_proxy_exception().code,
        "403"
    );
    assert_prior_writes(&pool).await;
    assert!(!scene.events().iter().any(|event| event.starts_with("map")));
    pool.close();
    fixture.close_async().await.unwrap();
}

async fn assert_prior_writes(pool: &deadpool_postgres::Pool) {
    let client = pool.get().await.unwrap();
    let role: Option<String> = client
        .query_one(
            r#"SELECT user_role FROM "LiteLLM_UserTable" WHERE user_id='canonical'"#,
            &[],
        )
        .await
        .unwrap()
        .get(0);
    let count: i64 = client
        .query_one(
            r#"SELECT count(*) FROM "LiteLLM_UserTable" WHERE user_id='subject'"#,
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!((role.as_deref(), count), (Some("proxy_admin"), 1));
}

#[tokio::test]
async fn single_fallback_passthrough_denied() {
    let mut scene = Scenario::default();
    scene.protected_route();
    assert_eq!(
        scene.run().await.unwrap_err().into_proxy_exception().code,
        "403"
    );
    assert!(scene.events().contains(&String::from("identity:false")));
}

#[tokio::test]
async fn claimed_header_keeps_lookup_failure() {
    let mut scene = Scenario::default();
    scene.claims(r#"{"teams":["missing"]}"#);
    scene.header("missing");
    assert_eq!(
        scene.run().await.unwrap_err().into_proxy_exception().code,
        "404"
    );
}

#[tokio::test]
async fn claimed_header_can_upsert() {
    let mut scene = Scenario::default();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.claims(r#"{"teams":["missing"]}"#);
    scene.header("missing");
    scene.settings.teams.team_id_upsert = true;
    scene.input.provisioning = Some(false);
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("missing")
    );
    assert!(scene.events().contains(&String::from("create:missing")));
}

#[tokio::test]
async fn rbac_selection_keeps_id_without_row() {
    let mut scene = Scenario::default();
    scene.claims(r#"{"teams":["a"]}"#);
    scene.input.team.team_id = Some(String::from("db"));
    let result = scene.run().await.unwrap();
    assert_eq!(result.team.team_id.as_deref(), Some("db"));
    assert!(result.team.team.is_none());
}

#[tokio::test]
async fn existing_row_skips_model_selection() {
    let mut scene = Scenario::default();
    scene.claims(r#"{"teams":["b"]}"#);
    scene.input.team.team_id = Some(String::from("a"));
    scene.input.team.team = Some(serde_json::from_str(r#"{"team_id":"a"}"#).unwrap());
    scene.protected_route();
    scene
        .settings
        .routes
        .team_allowed_routes
        .push(scene.request.route.clone());
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("a")
    );
    assert!(
        !scene
            .events()
            .iter()
            .any(|event| event.starts_with("read:"))
    );
}

#[tokio::test]
async fn managed_unchanged_grant_keeps_object() {
    let mut scene = Scenario::default();
    scene.managed();
    scene.claims(r#"{"team":"a"}"#);
    scene.world.grant = Some(String::from("a"));
    assert_eq!(
        scene
            .run()
            .await
            .unwrap()
            .team
            .team
            .unwrap()
            .fields
            .base
            .team_id,
        "a"
    );
    assert!(!scene.events().contains(&String::from("read:a:true")));
}

#[tokio::test]
async fn managed_default_is_unscoped() {
    let mut scene = Scenario::default();
    scene.managed();
    scene.claim_settings.team_id_default = Some(String::from("a"));
    scene.run().await.unwrap();
    assert!(
        scene
            .world
            .delegations
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .allowed_team_ids
            .is_none()
    );
}

#[tokio::test]
async fn managed_change_replaces_provisional_header() {
    let mut scene = Scenario::default();
    scene.managed();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.header("a");
    scene.world.grant = Some(String::from("db"));
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("db")
    );
}

#[tokio::test]
async fn protected_team_allowlist_is_consumed() {
    let mut scene = Scenario::default();
    scene.claims(r#"{"team":"a"}"#);
    scene.protected_route();
    scene
        .settings
        .routes
        .team_allowed_routes
        .push(scene.request.route.clone());
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("a")
    );
}

#[tokio::test]
async fn provisional_denial_preserves_upsert_override() {
    let mut scene = Scenario::default();
    scene.input.provisioning = Some(false);
    scene.settings.claims.user_id_upsert = true;
    scene.settings.routing.fallback_to_db_teams = true;
    scene.header("a");
    scene.run().await.unwrap_err();
    assert!(scene.events().contains(&String::from("identity:false")));
}

#[tokio::test]
async fn no_database_email_keeps_claim_and_org() {
    let mut scene = Scenario::default();
    scene.world.user = None;
    scene.input.identity.org_id = Some(String::from("original-org"));
    let result = scene.run().await.unwrap();
    assert_eq!(result.user_email.as_deref(), Some("claim@example.org"));
    assert_eq!(result.org_id.as_deref(), Some("original-org"));
    assert!(!result.is_proxy_admin);
    assert_eq!(result.agent_id.as_deref(), Some("unmanaged-agent"));
}

#[rstest::rstest]
#[case::absent(None, Some("original-org"))]
#[case::without_id(
    Some(r#"{"budget_id":"budget","created_by":"admin","updated_by":"admin"}"#),
    None
)]
#[case::resolved(Some(r#"{"organization_id":"resolved-org","budget_id":"budget","created_by":"admin","updated_by":"admin"}"#), Some("resolved-org"))]
#[case::empty_id(
    Some(
        r#"{"organization_id":"","budget_id":"budget","created_by":"admin","updated_by":"admin"}"#
    ),
    Some("")
)]
fn organization_row_controls_id(#[case] row: Option<&str>, #[case] expected: Option<&str>) {
    let mut scene = Scenario::default();
    scene.input.identity.org_id = Some(String::from("original-org"));
    let objects = Objects {
        organization: row.map(|json| serde_json::from_str(json).unwrap()),
        user: None,
        end_user: None,
        membership: None,
        effective_user_id: None,
    };
    let result = super::finish(&scene.input, scene.input.team.clone(), objects);
    assert_eq!(result.org_id.as_deref(), expected);
}

#[tokio::test]
async fn default_team_header_is_authorized() {
    let mut scene = Scenario::default();
    scene.claim_settings.team_id_default = Some(String::from("a"));
    scene.header("a");
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("a")
    );
}

#[tokio::test]
async fn default_team_without_db_fallback() {
    let mut scene = Scenario::default();
    scene.claim_settings.team_id_default = Some(String::from("a"));
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("a")
    );
}

#[tokio::test]
async fn config_boundary_drives_authorization() {
    use betterlite_config::loader::ConfigLoader;
    use std::collections::BTreeMap;
    let loader = ConfigLoader {
        lookup: BTreeMap::from([(String::from("RBAC"), String::from("true"))]),
    };
    let config = loader.load("general_settings:\n  enforce_rbac: os.environ/RBAC\n  litellm_jwtauth:\n    team_id_upsert: false\n    user_id_upsert: false\n    team_allowed_routes: []\n    enforce_team_based_model_access: true\n    fallback_to_db_teams: true\n").unwrap();
    let base = Scenario::default();
    let mut scene = Scenario {
        settings: config.sections.jwt_settings.clone(),
        enforce_rbac: config.sections.jwt_team_authorization.enforce_rbac,
        world: base.world,
        claim_settings: base.claim_settings,
        input: base.input,
        request: base.request,
        registry: base.registry,
    };
    assert_eq!(
        scene.run().await.unwrap_err().into_proxy_exception().code,
        "403"
    );
    scene
        .settings
        .routes
        .team_allowed_routes
        .push(String::from("openai_routes"));
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("db")
    );
}

#[tokio::test]
async fn missing_provisioning_never_creates_claim_team() {
    let mut scene = Scenario::default();
    scene.claims(r#"{"teams":["missing"]}"#);
    scene.header("missing");
    scene.settings.teams.team_id_upsert = true;
    assert_eq!(
        scene.run().await.unwrap_err().into_proxy_exception().code,
        "404"
    );
    assert!(
        !scene
            .events()
            .iter()
            .any(|event| event.starts_with("create"))
    );
}

#[tokio::test]
async fn passthrough_method_none_is_preserved() {
    let mut scene = Scenario::default();
    scene.input.team.team_id = Some(String::from("a"));
    scene.protected_route();
    scene.request.method = None;
    assert_eq!(
        scene.run().await.unwrap_err().into_proxy_exception().code,
        "403"
    );
    assert_eq!(scene.events(), ["read:a:false"]);
}

#[tokio::test]
async fn claim_team_blocks_db_fallback() {
    let mut scene = Scenario::default();
    scene.settings.routing.fallback_to_db_teams = true;
    scene.claims(r#"{"team":"a"}"#);
    assert_eq!(
        scene.run().await.unwrap().team.team_id.as_deref(),
        Some("a")
    );
}
