use std::collections::BTreeMap;
use std::sync::Arc;

use super::support::{Script, headers, lookup, settings, settings_with};

use crate::auth_team_lookup::lookup::TeamLookup;
use crate::jwt_db_teams::admin::{AttachedTeam, attach_admin_header_team};
use crate::jwt_db_teams::settings::DbTeamSettings;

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
    let empty_attached =
        attach_admin_header_team(LLM_ROUTE, Some(&empty), None, &lookup, &settings).await;
    assert_eq!(empty_attached, None);

    let teams = headers(&[("x-litellm-team-id", "team-a")]);
    let management_attached =
        attach_admin_header_team(MANAGEMENT_ROUTE, Some(&teams), None, &lookup, &settings).await;
    assert_eq!(management_attached, None);

    let no_headers = BTreeMap::new();
    let no_headers_attached =
        attach_admin_header_team(LLM_ROUTE, Some(&no_headers), None, &lookup, &settings).await;
    assert_eq!(no_headers_attached, None);
    let absent_header_attached =
        attach_admin_header_team(LLM_ROUTE, None, None, &lookup, &settings).await;
    assert_eq!(absent_header_attached, None);
    assert!(
        script.events().is_empty(),
        "no lookup may run: {:?}",
        script.events()
    );
}

#[tokio::test]
async fn admin_upsert_override_and_default() {
    let overridden = Arc::new(Script::new().with_provisioned(TEAM_NEW));
    let overridden_lookup = lookup(&overridden, true);
    let attached = upsert_attached(&overridden_lookup, Some(true), &settings())
        .await
        .expect("the explicit upsert creates the row");
    assert_eq!(attached.team_id, "team-new");
    assert_eq!(
        overridden.events(),
        vec!["team team-new", "provision team-new"]
    );

    let suppressed = Arc::new(Script::new().with_provisioned(TEAM_NEW));
    let suppressed_lookup = lookup(&suppressed, true);
    let suppressed_attached =
        upsert_attached(&suppressed_lookup, Some(false), &settings_with(true, &[])).await;
    assert_eq!(suppressed_attached, None);
    assert_eq!(suppressed.events(), vec!["team team-new"]);

    let defaulted = Arc::new(Script::new().with_provisioned(TEAM_NEW));
    let defaulted_lookup = lookup(&defaulted, true);
    let defaulted_attached = upsert_attached(&defaulted_lookup, None, &settings_with(true, &[]))
        .await
        .expect("a null override reads the handler setting");
    assert_eq!(defaulted_attached.team_id, "team-new");
    assert_eq!(
        defaulted.events(),
        vec!["team team-new", "provision team-new"]
    );
}

// the three upsert cases differ only in the argument and the handler setting
async fn upsert_attached(
    lookup: &TeamLookup,
    team_id_upsert: Option<bool>,
    settings: &DbTeamSettings,
) -> Option<AttachedTeam> {
    let teams = headers(&[("x-litellm-team-id", "team-new")]);
    attach_admin_header_team(LLM_ROUTE, Some(&teams), team_id_upsert, lookup, settings).await
}

#[tokio::test]
async fn admin_all_lookup_errors_warn_continue() {
    let teams = headers(&[("x-litellm-team-id", "team-x")]);
    let settings = settings();

    let absent = Arc::new(Script::new());
    let absent_lookup = lookup(&absent, true);
    let absent_attached =
        attach_admin_header_team(LLM_ROUTE, Some(&teams), None, &absent_lookup, &settings).await;
    assert_eq!(absent_attached, None);
    assert_eq!(absent.events(), vec!["team team-x"]);

    let no_database = lookup(&absent, false);
    let no_database_attached =
        attach_admin_header_team(LLM_ROUTE, Some(&teams), None, &no_database, &settings).await;
    assert_eq!(no_database_attached, None);

    let undecodable = Arc::new(Script::new().with_raw("team-x", r#"{"team_id": 5}"#));
    let undecodable_lookup = lookup(&undecodable, true);
    let undecodable_attached = attach_admin_header_team(
        LLM_ROUTE,
        Some(&teams),
        None,
        &undecodable_lookup,
        &settings,
    )
    .await;
    assert_eq!(undecodable_attached, None);
    assert_eq!(undecodable.events(), vec!["team team-x"]);
}

#[tokio::test]
async fn admin_success_assigns_header() {
    let script = Arc::new(Script::new().with_team(TEAM_A));
    let lookup = lookup(&script, true);
    let teams = headers(&[("X-LiteLLM-Team-ID", "team-a")]);
    let attached = attach_admin_header_team(LLM_ROUTE, Some(&teams), None, &lookup, &settings())
        .await
        .expect("the header team loads");
    assert_eq!(attached.team_id, "team-a");
    assert_eq!(attached.team.fields.base.team_id, "team-a");
    assert_eq!(attached.team.fields.base.models, vec!["model-a".to_owned()]);
    assert_eq!(script.events(), vec!["team team-a"]);
}
