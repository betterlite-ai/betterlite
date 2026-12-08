use axum::http::{Method, StatusCode};
use betterlite_db::policy_persistence::Deletion;
use betterlite_db::policy_versions::fixtures::rows::version_row;
use betterlite_policy::records::db::PolicyDBResponse;
use betterlite_policy::records::version::PolicyVersionListResponse;

use super::support::{Harness, caller, fixed_now, send};

const LIST: &str = "/policies/name/shared/versions";
const ALL_VERSIONS: &str = "/policies/name/shared/all-versions";

#[tokio::test]
async fn create_route_returns_the_new_draft() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v1", "shared", 1, "production", true))
        .await;

    let response = send(
        harness.router(),
        Method::POST,
        LIST,
        Some(&caller("alice")),
        Some("{}"),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    let body: PolicyDBResponse = response.json();
    assert_eq!(body.policy_name, "shared");
    assert_eq!(body.version_number, 2_i32);
    assert_eq!(body.version_status, "draft");
    assert_eq!(body.parent_version_id.as_deref(), Some("v1"));
    assert!(body.is_latest);
    assert_eq!(body.description.as_deref(), Some("the base policy"));
    assert_eq!(body.created_at, Some(fixed_now()));
    assert_eq!(body.published_at, None);
    assert_eq!(body.created_by.as_deref(), Some("alice"));
    assert_eq!(body.updated_by.as_deref(), Some("alice"));
    harness.close().await;
}

#[tokio::test]
async fn create_route_accepts_a_null_source_id() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v1", "shared", 1, "production", true))
        .await;

    let response = send(
        harness.router(),
        Method::POST,
        LIST,
        Some(&caller("alice")),
        Some(r#"{"source_policy_id": null}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    let body: PolicyDBResponse = response.json();
    assert_eq!(body.parent_version_id.as_deref(), Some("v1"));
    harness.close().await;
}

#[tokio::test]
async fn create_route_ignores_extra_body_fields() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v1", "shared", 1, "production", true))
        .await;

    let response = send(
        harness.router(),
        Method::POST,
        LIST,
        Some(&caller("alice")),
        Some(r#"{"source_policy_id": "v1", "unexpected": 1}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    let body: PolicyDBResponse = response.json();
    assert_eq!(body.parent_version_id.as_deref(), Some("v1"));
    harness.close().await;
}

#[tokio::test]
async fn create_route_maps_a_missing_source_to_404() {
    let harness = Harness::start().await;

    let response = send(
        harness.router(),
        Method::POST,
        LIST,
        Some(&caller("alice")),
        Some(r#"{"source_policy_id": "absent"}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(
        response.detail(),
        "Error creating new version: Source policy absent not found"
    );
    harness.close().await;
}

#[tokio::test]
async fn create_route_maps_a_name_without_production_to_404() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v1", "shared", 1, "draft", false))
        .await;

    let response = send(
        harness.router(),
        Method::POST,
        LIST,
        Some(&caller("alice")),
        Some("{}"),
    )
    .await;

    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(
        response.detail(),
        "Error creating new version: No production version found for policy 'shared'"
    );
    harness.close().await;
}

#[tokio::test]
async fn create_route_maps_a_source_of_another_name_to_500() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("other-id", "other", 1, "production", true))
        .await;

    let response = send(
        harness.router(),
        Method::POST,
        LIST,
        Some(&caller("alice")),
        Some(r#"{"source_policy_id": "other-id"}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response.detail(),
        "Error creating new version: Source policy name 'other' does not match 'shared'"
    );
    harness.close().await;
}

#[tokio::test]
async fn create_route_reports_a_database_failure_as_500() {
    let harness = Harness::start().await;
    harness.drop_policy_table().await;

    let response = send(
        harness.router(),
        Method::POST,
        LIST,
        Some(&caller("alice")),
        Some("{}"),
    )
    .await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response.detail(),
        "Error creating new version: the database statement failed"
    );
    harness.close().await;
}

#[tokio::test]
async fn status_route_publishes_a_draft() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v1", "shared", 1, "draft", true))
        .await;

    let response = send(
        harness.router(),
        Method::PUT,
        "/policies/v1/status",
        Some(&caller("alice")),
        Some(r#"{"version_status": "published"}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    let body: PolicyDBResponse = response.json();
    assert_eq!(body.version_status, "published");
    assert_eq!(body.published_at, Some(fixed_now()));
    assert_eq!(body.updated_at, Some(fixed_now()));
    assert_eq!(body.updated_by.as_deref(), Some("alice"));
    harness.close().await;
}

#[tokio::test]
async fn status_route_promotes_a_published_version() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v1", "shared", 1, "published", false))
        .await;
    harness
        .insert(version_row("v2", "shared", 2, "production", true))
        .await;

    let response = send(
        harness.router(),
        Method::PUT,
        "/policies/v1/status",
        Some(&caller("alice")),
        Some(r#"{"version_status": "production"}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    let body: PolicyDBResponse = response.json();
    assert_eq!(body.version_status, "production");
    assert_eq!(body.production_at, Some(fixed_now()));
    assert_eq!(body.updated_at, Some(fixed_now()));
    assert_eq!(body.updated_by.as_deref(), Some("alice"));
    harness.close().await;
}

#[tokio::test]
async fn status_route_maps_an_invalid_status_to_400() {
    let harness = Harness::start().await;

    let response = send(
        harness.router(),
        Method::PUT,
        "/policies/absent/status",
        Some(&caller("alice")),
        Some(r#"{"version_status": "draft"}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response.detail(),
        "Error updating version status: Invalid status 'draft'. Use 'published' or 'production'."
    );
    harness.close().await;
}

#[tokio::test]
async fn status_route_maps_publishing_a_production_version_to_400() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v1", "shared", 1, "production", true))
        .await;

    let response = send(
        harness.router(),
        Method::PUT,
        "/policies/v1/status",
        Some(&caller("alice")),
        Some(r#"{"version_status": "published"}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response.detail(),
        "Error updating version status: Only draft versions can be published. Current status: 'production'."
    );
    harness.close().await;
}

#[tokio::test]
async fn status_route_maps_promoting_a_production_version_to_400() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v1", "shared", 1, "production", true))
        .await;

    let response = send(
        harness.router(),
        Method::PUT,
        "/policies/v1/status",
        Some(&caller("alice")),
        Some(r#"{"version_status": "production"}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response.detail(),
        "Error updating version status: Only draft or published versions can be promoted to production. Current: 'production'."
    );
    harness.close().await;
}

#[tokio::test]
async fn status_route_maps_promoting_a_draft_to_400() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v1", "shared", 1, "draft", true))
        .await;

    let response = send(
        harness.router(),
        Method::PUT,
        "/policies/v1/status",
        Some(&caller("alice")),
        Some(r#"{"version_status": "production"}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        response.detail(),
        "Error updating version status: Cannot promote draft directly to production. Publish the version first."
    );
    harness.close().await;
}

#[tokio::test]
async fn status_route_maps_a_missing_version_to_404() {
    let harness = Harness::start().await;

    let response = send(
        harness.router(),
        Method::PUT,
        "/policies/absent/status",
        Some(&caller("alice")),
        Some(r#"{"version_status": "published"}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::NOT_FOUND);
    assert_eq!(
        response.detail(),
        "Error updating version status: Policy with ID absent not found"
    );
    harness.close().await;
}

#[tokio::test]
async fn status_route_reports_a_database_failure_as_500() {
    let harness = Harness::start().await;
    harness.drop_policy_table().await;

    let response = send(
        harness.router(),
        Method::PUT,
        "/policies/v1/status",
        Some(&caller("alice")),
        Some(r#"{"version_status": "published"}"#),
    )
    .await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response.detail(),
        "Error updating version status: the database statement failed"
    );
    harness.close().await;
}

#[tokio::test]
async fn delete_route_returns_the_message() {
    let harness = Harness::start().await;
    harness
        .insert(version_row("v1", "shared", 1, "production", true))
        .await;
    harness
        .insert(version_row("v2", "shared", 2, "draft", false))
        .await;

    let response = send(
        harness.router(),
        Method::DELETE,
        ALL_VERSIONS,
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::OK);
    let body: Deletion = response.json();
    assert_eq!(
        body.message,
        "All versions of policy 'shared' deleted successfully"
    );
    assert_eq!(body.warning, None);

    let listed = send(
        harness.router(),
        Method::GET,
        LIST,
        Some(&caller("alice")),
        None,
    )
    .await;
    let list: PolicyVersionListResponse = listed.json();
    assert_eq!(list.total_count, 0);
    harness.close().await;
}

#[tokio::test]
async fn delete_route_reports_a_database_failure_as_500() {
    let harness = Harness::start().await;
    harness.drop_policy_table().await;

    let response = send(
        harness.router(),
        Method::DELETE,
        ALL_VERSIONS,
        Some(&caller("alice")),
        None,
    )
    .await;

    assert_eq!(response.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        response.detail(),
        "Error deleting all versions: the database statement failed"
    );
    harness.close().await;
}
