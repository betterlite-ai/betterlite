use betterlite_policy::records::db::PolicyDBResponse;
use betterlite_policy::registry::PolicySource;

use super::support::{Case, condition, row, start};
use crate::policy_versions::list;

fn assert_newest_version(newest: &PolicyDBResponse) {
    assert_newest_identity(newest);
    assert_newest_content(newest);
    assert_newest_audit(newest);
}

fn assert_newest_identity(newest: &PolicyDBResponse) {
    assert_eq!(newest.version_number, 3_i32);
    assert_eq!(newest.version_status, "draft");
    assert!(newest.is_latest);
    assert_eq!(newest.parent_version_id, None);
    assert_eq!(newest.published_at, None);
    assert_eq!(newest.production_at, None);
}

fn assert_newest_content(newest: &PolicyDBResponse) {
    assert_eq!(newest.inherit.as_deref(), Some("base-model"));
    assert_eq!(newest.description.as_deref(), Some("the base policy"));
    assert_eq!(newest.guardrails_add, ["guard-a"]);
    assert_eq!(newest.guardrails_remove, ["guard-b"]);
    assert_eq!(newest.condition, Some(condition("gpt-4")));
    assert_eq!(newest.pipeline, None);
}

fn assert_newest_audit(newest: &PolicyDBResponse) {
    assert_eq!(newest.created_at, Some(start()));
    assert_eq!(newest.updated_at, Some(start()));
    assert_eq!(newest.created_by, None);
    assert_eq!(newest.updated_by, None);
    assert_eq!(newest.definition_location, PolicySource::Db);
}

#[tokio::test]
async fn list_returns_the_versions_of_a_name_newest_first() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", false))
        .await;
    case.insert(row("v2", "shared", 2, "published", false))
        .await;
    case.insert(row("v3", "shared", 3, "draft", true)).await;
    case.insert(row("other", "other", 1, "production", true))
        .await;

    let response = list::get_versions_by_policy_name(&case.service(), "shared")
        .await
        .expect("the versions list");

    assert_eq!(response.policy_name, "shared");
    assert_eq!(response.total_count, 3);
    let ids: Vec<&str> = response
        .versions
        .iter()
        .map(|version| version.policy_id.as_str())
        .collect();
    assert_eq!(ids, ["v3", "v2", "v1"]);
    assert_newest_version(response.versions.first().expect("the newest version"));
    case.close().await;
}

#[tokio::test]
async fn list_of_an_unknown_name_is_empty() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", true))
        .await;

    let response = list::get_versions_by_policy_name(&case.service(), "absent")
        .await
        .expect("the versions list");

    assert_eq!(response.policy_name, "absent");
    assert_eq!(response.total_count, 0);
    assert!(response.versions.is_empty());
    case.close().await;
}

#[tokio::test]
async fn list_reports_a_database_failure_with_its_prefix() {
    let case = Case::start().await;
    case.drop_policy_table().await;

    let error = list::get_versions_by_policy_name(&case.service(), "shared")
        .await
        .expect_err("the table is gone");

    assert_eq!(
        error.to_string(),
        "Error getting versions: the database statement failed"
    );
    case.close().await;
}
