use super::super::routes::router;
use super::super::testing::support::{send, state};
use super::super::testing::{Fixture, Observations};
use crate::config_overlay_port::ConfigOverlayPortError;
use axum::{body::Body, http::Request};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tower::ServiceExt as _;

#[rstest]
#[case::user("/get/internal_user_settings", None)]
#[case::team("/get/default_team_settings", None)]
#[case::team_query("/update/internal_user_settings", Some(r#"{"teams":["a"]}"#))]
#[case::org_query("/update/default_team_settings", Some(r#"{"organization_id":"org"}"#))]
#[tokio::test]
async fn get_reload_database_unavailable_body(#[case] path: &str, #[case] input: Option<&str>) {
    let fake = Arc::new(Fixture {
        failure: Some(ConfigOverlayPortError::DatabaseUnavailable),
        config: BTreeMap::new(),
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    });
    let (status, body) = send(&fake, state(&fake, true), path, input).await;
    assert_eq!(status, 503);
    assert_eq!(body, serde_json::from_str::<JsonValue>(r#"{"error":{"message":"Service Unavailable, the authentication database is temporarily unreachable. Please retry shortly.","type":"no_db_connection","param":"None","code":"503"}}"#).unwrap());
    assert_eq!(fake.observed.events.lock().unwrap().len(), 1);
}

#[rstest]
#[case::user_reload("/get/internal_user_settings", ConfigOverlayPortError::Reload, None)]
#[case::team_reload("/get/default_team_settings", ConfigOverlayPortError::Reload, None)]
#[case::user_pass(
    "/get/internal_user_settings",
    ConfigOverlayPortError::PassThrough,
    None
)]
#[case::team_pass(
    "/get/default_team_settings",
    ConfigOverlayPortError::PassThrough,
    None
)]
#[case::team_query(
    "/update/internal_user_settings",
    ConfigOverlayPortError::Reload,
    Some(r#"{"teams":["a"]}"#)
)]
#[case::org_query(
    "/update/default_team_settings",
    ConfigOverlayPortError::Reload,
    Some(r#"{"organization_id":"org"}"#)
)]
#[tokio::test]
async fn get_reload_failure_body(
    #[case] path: &str,
    #[case] failure: ConfigOverlayPortError,
    #[case] input: Option<&str>,
) {
    let fake = Arc::new(Fixture {
        failure: Some(failure),
        config: BTreeMap::new(),
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    });
    let (status, body) = send(&fake, state(&fake, true), path, input).await;
    assert_eq!(status, 500);
    assert_eq!(
        body,
        serde_json::from_str::<JsonValue>(
            r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
        )
        .unwrap()
    );
}

#[rstest]
#[case::user(
    "/get/internal_user_settings",
    "default_internal_user_params",
    "user_role",
    "\"internal_user\""
)]
#[case::team(
    "/get/default_team_settings",
    "default_team_params",
    "models",
    "[\"x\"]"
)]
#[tokio::test]
async fn get_reads_overlay_and_schema(
    #[case] path: &str,
    #[case] setting: &str,
    #[case] field: &str,
    #[case] value: &str,
) {
    let config = serde_json::from_str(&format!(
        r#"{{"litellm_settings":{{"{setting}":{{"{field}":{value}}}}}}}"#
    ))
    .unwrap();
    let fake = Arc::new(Fixture {
        config,
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        failure: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    });
    let (status, body) = send(&fake, state(&fake, false), path, None).await;
    assert_eq!(status, 200);
    assert_eq!(
        body["values"][field],
        serde_json::from_str::<JsonValue>(value).unwrap()
    );
    assert!(
        body["field_schema"]["properties"][field]["description"]
            .as_str()
            .unwrap()
            .starts_with("Default")
    );
    assert_eq!(*fake.observed.events.lock().unwrap(), ["reload"]);
}

#[rstest]
#[case::user_role(
    "/get/internal_user_settings",
    "default_internal_user_params",
    r#"{"user_role":"org_admin"}"#
)]
#[case::user_teams(
    "/get/internal_user_settings",
    "default_internal_user_params",
    r#"{"teams":[{"max_budget_in_team":1}]}"#
)]
#[case::team_permissions(
    "/get/default_team_settings",
    "default_team_params",
    r#"{"team_member_permissions":["/bogus"]}"#
)]
#[case::unknown_key(
    "/get/internal_user_settings",
    "default_internal_user_params",
    r#"{"unrecognized":true}"#
)]
#[tokio::test]
async fn get_invalid_stored_settings_is_500(
    #[case] path: &str,
    #[case] setting: &str,
    #[case] stored: &str,
) {
    let config = serde_json::from_str(&format!(
        r#"{{"litellm_settings":{{"{setting}":{stored}}}}}"#
    ))
    .unwrap();
    let fake = Arc::new(Fixture {
        config,
        teams: BTreeSet::new(),
        organizations: BTreeSet::new(),
        failed_team: None,
        failure: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    });
    let (status, body) = send(&fake, state(&fake, false), path, None).await;
    assert_eq!(status, 500);
    assert_eq!(
        body,
        serde_json::from_str::<JsonValue>(
            r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#
        )
        .unwrap()
    );
    assert_eq!(*fake.observed.events.lock().unwrap(), ["reload"]);
}

#[tokio::test]
async fn oversized_patch_is_413() {
    let fake = Arc::new(Fixture::default());
    let request = Request::builder()
        .method("PATCH")
        .uri("/update/internal_user_settings")
        .extension(master_caller())
        .body(Body::from(" ".repeat(0x0010_0001)))
        .unwrap();
    let response = router(state(&fake, true), Arc::<Fixture>::clone(&fake))
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 413);
}

#[rstest]
#[case::duplicate(r#"{"teams":["z","a","a","z"]}"#, "Duplicate default team id(s): z, a. List each default team only once.", Vec::<String>::new())]
#[case::missing(r#"{"teams":["z","a"," b "]}"#, "Team(s) not found: z, a,  b . A team must exist before it can be set as a default team for new users.", vec!["teams:z,a, b ".to_owned()])]
#[tokio::test]
async fn references_keep_input_order(
    #[case] input: &str,
    #[case] message: &str,
    #[case] events: Vec<String>,
) {
    let fake = Arc::new(Fixture::default());
    let (status, body) = send(
        &fake,
        state(&fake, true),
        "/update/internal_user_settings",
        Some(input),
    )
    .await;
    assert_eq!(status, 400);
    assert_eq!(body["detail"]["error"], message);
    assert_eq!(*fake.observed.events.lock().unwrap(), events);
    assert!(fake.observed.runtime.lock().unwrap().is_none());
}

#[rstest]
#[case::empty_org("/update/default_team_settings", r#"{"organization_id":""}"#, vec!["org:".to_owned()], 400)]
#[case::missing_org("/update/default_team_settings", r#"{"organization_id":"x"}"#, vec!["org:x".to_owned()], 400)]
#[case::empty_teams("/update/internal_user_settings", r#"{"teams":[]}"#, vec!["reload".to_owned(),"publish".to_owned(),"save".to_owned(),"audit".to_owned()], 200)]
#[tokio::test]
async fn empty_references(
    #[case] path: &str,
    #[case] body: &str,
    #[case] events: Vec<String>,
    #[case] status: u16,
) {
    let fake = Arc::new(Fixture::default());
    assert_eq!(
        send(&fake, state(&fake, true), path, Some(body)).await.0,
        status
    );
    assert_eq!(*fake.observed.events.lock().unwrap(), events);
}

#[rstest]
#[case::enabled(true, 200)]
#[case::disabled(false, 500)]
#[tokio::test]
async fn budgets_precede_storage_and_continue(#[case] enabled: bool, #[case] expected: u16) {
    let fake = Arc::new(Fixture {
        teams: ["a", "b", "c"].map(str::to_owned).into_iter().collect(),
        failed_team: Some("b".to_owned()),
        config: BTreeMap::new(),
        organizations: BTreeSet::new(),
        failure: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    });
    let body = r#"{"teams":[{"team_id":"a","max_budget_in_team":1},{"team_id":"b","max_budget_in_team":2},{"team_id":"c","max_budget_in_team":0}]}"#;
    let (status, _) = send(
        &fake,
        state(&fake, enabled),
        "/update/internal_user_settings",
        Some(body),
    )
    .await;
    assert_eq!(status, expected);
    assert_eq!(
        *fake.observed.budgets.lock().unwrap(),
        BTreeMap::from([
            ("a".to_owned(), Some("1".to_owned())),
            ("c".to_owned(), Some("0".to_owned()))
        ])
    );
    let events = fake.observed.events.lock().unwrap();
    assert_eq!(
        &events[..4],
        [
            "teams:a,b,c",
            "budget:a:master_key",
            "budget:b:master_key",
            "budget:c:master_key"
        ]
    );
    assert_eq!(fake.observed.runtime.lock().unwrap().is_some(), enabled);
}

#[rstest]
#[case::user(
    "/update/internal_user_settings",
    r#"{"teams":["a"]}"#,
    "Internal user settings updated successfully",
    "default_internal_user_params"
)]
#[case::team(
    "/update/default_team_settings",
    r#"{"organization_id":"org","max_budget":0}"#,
    "Default team settings updated successfully",
    "default_team_params"
)]
#[tokio::test]
async fn replacement_and_exact_success(
    #[case] path: &str,
    #[case] input: &str,
    #[case] message: &str,
    #[case] setting: &str,
) {
    let config = serde_json::from_str(&format!(
        r#"{{"litellm_settings":{{"{setting}":{{"budget_duration":"daily"}}}}}}"#
    ))
    .unwrap();
    let fake = Arc::new(Fixture {
        config,
        teams: BTreeSet::from(["a".to_owned()]),
        organizations: BTreeSet::from(["org".to_owned()]),
        failed_team: None,
        failure: None,
        fail_save: false,
        postgres: None,
        observed: Observations::default(),
    });
    let (status, body) = send(&fake, state(&fake, true), path, Some(input)).await;
    assert_eq!(status, 200);
    assert_eq!(body["message"], message);
    assert_eq!(body["status"], "success");
    assert!(body["settings"].get("budget_duration").is_none());
    assert_eq!(
        fake.observed.runtime.lock().unwrap().as_ref(),
        Some(&body["settings"])
    );
    assert_eq!(
        fake.observed
            .saved
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .get(setting),
        Some(&body["settings"])
    );
    assert!(fake.observed.budgets.lock().unwrap().is_empty());
    assert_eq!(fake.observed.audits.lock().unwrap().len(), 1);
}

#[rstest]
#[case::teams("/update/internal_user_settings", r#"{"teams":["a"]}"#, 500)]
#[case::org("/update/default_team_settings", r#"{"organization_id":""}"#, 500)]
#[case::empty("/update/internal_user_settings", r#"{"teams":[]}"#, 200)]
#[tokio::test]
async fn missing_database_guard(#[case] path: &str, #[case] input: &str, #[case] status: u16) {
    let fake = Arc::new(Fixture::default());
    let mut routes = state(&fake, true);
    routes.references = None;
    let (actual, body) = send(&fake, routes, path, Some(input)).await;
    assert_eq!(actual, status);
    if status == 500 {
        assert_eq!(
            body["detail"]["error"],
            "Database not connected. Please connect a database."
        );
    }
}

#[tokio::test]
async fn invalid_patch_is_422_before_effects() {
    let fake = Arc::new(Fixture::default());
    let (status, body) = send(
        &fake,
        state(&fake, true),
        "/update/internal_user_settings",
        Some(r#"{"user_role":"org_admin"}"#),
    )
    .await;
    assert_eq!(status, 422);
    assert_eq!(body["detail"][0]["loc"][1], "user_role");
    assert!(fake.observed.events.lock().unwrap().is_empty());
}
