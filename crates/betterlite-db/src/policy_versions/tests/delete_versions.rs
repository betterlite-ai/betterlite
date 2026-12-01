use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::registry::PolicySource;
use betterlite_policy::row_adapter::{PolicyClause, PolicyTable as _, PolicyTableSource as _};

use super::support::{Case, config_policy, row};

const CONFIG_RESTORED: &str =
    "All DB versions were deleted. The config-defined policy with the same name is active again.";

#[tokio::test]
async fn delete_removes_every_version_of_the_name() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", false))
        .await;
    case.insert(row("v2", "shared", 2, "published", false))
        .await;
    case.insert(row("v3", "shared", 3, "draft", true)).await;
    case.insert(row("other", "other", 1, "production", true))
        .await;

    let deletion = case
        .service()
        .delete_all_versions("shared")
        .await
        .expect("the versions are deleted");

    assert_eq!(
        deletion.message,
        "All versions of policy 'shared' deleted successfully"
    );
    assert_eq!(deletion.warning, None);
    assert!(case.rows("shared").await.is_empty());
    assert_eq!(case.rows("other").await.len(), 1);
    case.close().await;
}

#[tokio::test]
async fn delete_restores_the_config_policy_with_the_warning() {
    let case = Case::start().await;
    case.with_config_policy("shared", config_policy("from config"));
    case.registry().add_policy(
        "shared",
        config_policy("from the database"),
        PolicySource::Db,
    );
    case.insert(row("v1", "shared", 1, "production", true))
        .await;

    let deletion = case
        .service()
        .delete_all_versions("shared")
        .await
        .expect("the versions are deleted");

    assert_eq!(
        deletion.message,
        "All versions of policy 'shared' deleted successfully"
    );
    assert_eq!(deletion.warning.as_deref(), Some(CONFIG_RESTORED));
    let registry = case.registry();
    assert_eq!(registry.sources.get("shared"), Some(&PolicySource::Config));
    assert_eq!(
        registry.policies.get("shared"),
        Some(&config_policy("from config"))
    );
    drop(registry);
    case.close().await;
}

#[tokio::test]
async fn delete_of_an_unknown_name_succeeds_without_a_warning() {
    let case = Case::start().await;

    let deletion = case
        .service()
        .delete_all_versions("absent")
        .await
        .expect("an unknown name is fine");

    assert_eq!(
        deletion.message,
        "All versions of policy 'absent' deleted successfully"
    );
    assert_eq!(deletion.warning, None);
    case.close().await;
}

#[tokio::test]
async fn delete_keeps_the_draft_and_published_map() {
    let case = Case::start().await;
    let replaced = case.registry().policies_by_id.insert(
        String::from("policy_1"),
        (String::from("shared"), config_policy("draft")),
    );
    assert_eq!(replaced, None);
    case.insert(row("v1", "shared", 1, "draft", true)).await;

    let deletion = case
        .service()
        .delete_all_versions("shared")
        .await
        .expect("the versions are deleted");
    assert_eq!(deletion.warning, None);

    let registry = case.registry();
    assert!(registry.policies_by_id.contains_key("policy_1"));
    drop(registry);
    case.close().await;
}

#[tokio::test]
async fn delete_row_returns_the_removed_row() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", false))
        .await;
    case.insert(row("v2", "shared", 2, "draft", true)).await;
    let filter = PolicyClause::from([(
        String::from("policy_id"),
        JsonValue::String(String::from("v1")),
    )]);

    let removed = case
        .tables
        .policy_table()
        .delete(filter)
        .await
        .expect("the row deletes")
        .expect("the row was there");

    assert_eq!(removed.policy_id, "v1");
    let remaining = case.rows("shared").await;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].policy_id, "v2");
    case.close().await;
}

#[tokio::test]
async fn delete_reports_a_database_failure_with_its_prefix() {
    let case = Case::start().await;
    case.drop_policy_table().await;

    let error = case
        .service()
        .delete_all_versions("shared")
        .await
        .expect_err("the table is gone");

    assert_eq!(
        error.to_string(),
        "Error deleting all versions: the database statement failed"
    );
    case.close().await;
}
