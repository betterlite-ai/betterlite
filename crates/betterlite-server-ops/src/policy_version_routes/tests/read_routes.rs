use axum::http::{Method, StatusCode};
use betterlite_db::policy_versions::fixtures::rows::version_row;
use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::version::{
    PolicyVersionCompareResponse, PolicyVersionListResponse,
};

use super::support::{Harness, caller, send, start};

const LIST: &str = "/policies/name/shared/versions";
const COMPARE: &str = "/policies/compare?version_a=v1&version_b=v2";

#[tokio::test]
async fn list_route_returns_the_versions_newest_first() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v1", "shared", 1, "production", false))
        .await;
    harness
        .insert(version_row("v2", "shared", 2, "draft", true))
        .await;

    let response = send(
        harness.router(),
        Method::GET,
        LIST,
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    let body: PolicyVersionListResponse = response.json();
    assert_eq!(body.policy_name, "shared");
    assert_eq!(body.total_count, 2);
    let ids: Vec<&str> = body
        .versions
        .iter()
        .map(|version| version.policy_id.as_str())
        .collect();
    assert_eq!(ids, ["v2", "v1"]);
    assert_eq!(body.versions[0].version_status, "draft");
    assert_eq!(body.versions[0].created_at, Some(start()));
    harness.close().await;
}

#[tokio::test]
async fn list_route_returns_an_empty_list_for_an_unknown_name() {
    let harness = Harness::start().await;

    let response = send(
        harness.router(),
        Method::GET,
        LIST,
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    let body: PolicyVersionListResponse = response.json();
    assert_eq!(body.policy_name, "shared");
    assert_eq!(body.total_count, 0);
    assert!(body.versions.is_empty());
    harness.close().await;
}

#[tokio::test]
async fn list_route_reports_a_database_failure_as_500() {
    let harness = Harness::start().await;
    harness.drop_policy_table().await;

    let response = send(
        harness.router(),
        Method::GET,
        LIST,
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response.detail(),
        "Error getting versions: the database statement failed"
    );
    harness.close().await;
}

#[tokio::test]
async fn compare_route_returns_the_field_diffs() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v1", "shared", 1, "production", true))
        .await;
    let mut changed = version_row("v2", "shared", 2, "draft", false);
    changed.insert(
        String::from("description"),
        JsonValue::String(String::from("the other policy")),
    );
    harness.insert(changed).await;

    let response = send(
        harness.router(),
        Method::GET,
        COMPARE,
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    let body: PolicyVersionCompareResponse = response.json();
    assert_eq!(body.version_a.policy_id, "v1");
    assert_eq!(body.version_b.policy_id, "v2");
    assert_eq!(body.field_diffs.len(), 1);
    let diff = body
        .field_diffs
        .get("description")
        .expect("the description differs");
    assert_eq!(
        diff.get("version_a"),
        Some(&JsonValue::String(String::from("the base policy")))
    );
    assert_eq!(
        diff.get("version_b"),
        Some(&JsonValue::String(String::from("the other policy")))
    );
    harness.close().await;
}

#[tokio::test]
async fn compare_route_maps_a_missing_version_to_404() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v2", "shared", 2, "draft", true))
        .await;

    let response = send(
        harness.router(),
        Method::GET,
        "/policies/compare?version_a=absent&version_b=v2",
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(
        response.detail(),
        "Error comparing versions: Policy absent not found"
    );
    harness.close().await;
}

#[tokio::test]
async fn compare_route_reports_a_database_failure_as_500() {
    let harness = Harness::start().await;
    harness.drop_policy_table().await;

    let response = send(
        harness.router(),
        Method::GET,
        COMPARE,
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response.detail(),
        "Error comparing versions: the database statement failed"
    );
    harness.close().await;
}
