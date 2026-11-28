use std::collections::BTreeMap;
use std::sync::Arc;

use super::support::{Script, headers, lookup, settings, settings_with};

use crate::jwt_db_teams::admin::attach_team_from_header_for_admin;

const TEAM_A: &str = r#"{"team_id": "team-a", "models": ["model-a"]}"#;
const TEAM_NEW: &str = r#"{"team_id": "team-new"}"#;
const LLM_ROUTE: &str = "/v1/chat/completions";
const MANAGEMENT_ROUTE: &str = "/team/info";

#[tokio::test]
async fn admin_header_empty_or_management_skips() {
    let script = Arc::new(Script::new().with_team(TEAM_A));
    let lookup = lookup(&script, true);
    let settings = settings();
    let empty = headers(&[("x-litellm-team-id", "")]);
    let attached =
        attach_team_from_header_for_admin(LLM_ROUTE, Some(&empty), None, &lookup, &settings).await;
    assert_eq!(attached, None);

    let teams = headers(&[("x-litellm-team-id", "team-a")]);
    let attached =
        attach_team_from_header_for_admin(MANAGEMENT_ROUTE, Some(&teams), None, &lookup, &settings)
            .await;
    assert_eq!(attached, None);

    let no_headers = BTreeMap::new();
    let attached =
        attach_team_from_header_for_admin(LLM_ROUTE, Some(&no_headers), None, &lookup, &settings)
            .await;
    assert_eq!(attached, None);
    let attached =
        attach_team_from_header_for_admin(LLM_ROUTE, None, None, &lookup, &settings).await;
    assert_eq!(attached, None);
    assert!(
        script.events().is_empty(),
        "no lookup may run: {:?}",
        script.events()
    );
}

#[tokio::test]
async fn admin_upsert_override_and_default() {
    let teams = headers(&[("x-litellm-team-id", "team-new")]);

    let overridden = Arc::new(Script::new().with_provisioned(TEAM_NEW));
    let lookup = lookup(&overridden, true);
    let attached = attach_team_from_header_for_admin(
        LLM_ROUTE,
        Some(&teams),
        Some(true),
        &lookup,
        &settings(),
    )
    .await
    .expect("the explicit upsert creates the row");
    assert_eq!(attached.team_id, "team-new");
    assert_eq!(
        overridden.events(),
        vec!["team team-new", "provision team-new"]
    );

    let suppressed = Arc::new(Script::new().with_provisioned(TEAM_NEW));
    let lookup = lookup(&suppressed, true);
    let attached = attach_team_from_header_for_admin(
        LLM_ROUTE,
        Some(&teams),
        Some(false),
        &lookup,
        &settings_with(true, &[]),
    )
    .await;
    assert_eq!(attached, None);
    assert_eq!(suppressed.events(), vec!["team team-new"]);

    let defaulted = Arc::new(Script::new().with_provisioned(TEAM_NEW));
    let lookup = lookup(&defaulted, true);
    let attached = attach_team_from_header_for_admin(
        LLM_ROUTE,
        Some(&teams),
        None,
        &lookup,
        &settings_with(true, &[]),
    )
    .await
    .expect("a null override reads the handler setting");
    assert_eq!(attached.team_id, "team-new");
    assert_eq!(
        defaulted.events(),
        vec!["team team-new", "provision team-new"]
    );
}

#[tokio::test]
async fn admin_all_lookup_errors_warn_continue() {
    let teams = headers(&[("x-litellm-team-id", "team-x")]);
    let settings = settings();

    let absent = Arc::new(Script::new());
    let lookup = lookup(&absent, true);
    let attached =
        attach_team_from_header_for_admin(LLM_ROUTE, Some(&teams), None, &lookup, &settings).await;
    assert_eq!(attached, None);
    assert_eq!(absent.events(), vec!["team team-x"]);

    let no_database = lookup(&absent, false);
    let attached =
        attach_team_from_header_for_admin(LLM_ROUTE, Some(&teams), None, &no_database, &settings)
            .await;
    assert_eq!(attached, None);

    let undecodable = Arc::new(Script::new().with_raw("team-x", r#"{"team_id": 5}"#));
    let lookup = lookup(&undecodable, true);
    let attached =
        attach_team_from_header_for_admin(LLM_ROUTE, Some(&teams), None, &lookup, &settings).await;
    assert_eq!(attached, None);
    assert_eq!(undecodable.events(), vec!["team team-x"]);
}

#[tokio::test]
async fn admin_success_assigns_header() {
    let script = Arc::new(Script::new().with_team(TEAM_A));
    let lookup = lookup(&script, true);
    let teams = headers(&[("X-LiteLLM-Team-ID", "team-a")]);
    let attached =
        attach_team_from_header_for_admin(LLM_ROUTE, Some(&teams), None, &lookup, &settings())
            .await
            .expect("the header team loads");
    assert_eq!(attached.team_id, "team-a");
    assert_eq!(attached.team.fields.base.team_id, "team-a");
    assert_eq!(attached.team.fields.base.models, vec!["model-a".to_owned()]);
    assert_eq!(script.events(), vec!["team team-a"]);
}
