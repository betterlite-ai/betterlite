use betterlite_policy::pipeline::json_value::JsonValue;
use betterlite_policy::records::JsonObject;
use betterlite_policy::registry::PolicySource;
use betterlite_policy::values::{ModelPatterns, Policy, PolicyCondition};

use super::support::{Case, config_policy, fixed_now, row, with_dates};

const PUBLISHED_AT: &str = "2026-01-15T08:00:00Z";
const PRODUCTION_AT: &str = "2026-01-20T08:00:00Z";

fn assert_promoted_policy(policy: &Policy) {
    assert_eq!(policy.inherit.as_deref(), Some("base-model"));
    assert_eq!(policy.description.as_deref(), Some("the base policy"));
    assert_eq!(policy.guardrails.add, Some(vec![String::from("guard-a")]));
    assert_eq!(
        policy.guardrails.remove,
        Some(vec![String::from("guard-b")])
    );
    assert_eq!(
        policy.condition,
        Some(PolicyCondition {
            model: Some(ModelPatterns::One(String::from("gpt-4"))),
        })
    );
    assert_eq!(policy.pipeline, None);
}

fn register_config_and_db_policies(case: &Case) {
    case.with_config_policy("shared", config_policy("from config"));
    case.registry().add_policy(
        "shared",
        config_policy("from the database"),
        PolicySource::Db,
    );
}

fn broken_pipeline_row() -> JsonObject {
    let mut broken = row("v2", "shared", 2, "published", true);
    broken.insert(
        String::from("pipeline"),
        JsonValue::Object(JsonObject::from([
            (
                String::from("mode"),
                JsonValue::String(String::from("pre_call")),
            ),
            (String::from("steps"), JsonValue::Array(Vec::new())),
        ])),
    );
    broken
}

#[tokio::test]
async fn status_publishes_a_draft_and_leaves_the_registry_alone() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", false))
        .await;
    case.insert(row("v2", "shared", 2, "draft", true)).await;

    let updated = case
        .service()
        .update_version_status("v2", "published", Some("alice"))
        .await
        .expect("the draft is published");

    assert_eq!(updated.version_status, "published");
    assert_eq!(updated.published_at, Some(fixed_now()));
    assert_eq!(updated.updated_at, Some(fixed_now()));
    assert_eq!(updated.updated_by.as_deref(), Some("alice"));
    assert_eq!(updated.production_at, None);
    let stored = case.row("v2").await;
    assert_eq!(stored.version_status.as_deref(), Some("published"));
    let registry = case.registry();
    assert!(registry.policies.is_empty());
    assert!(registry.sources.is_empty());
    drop(registry);
    case.close().await;
}

#[tokio::test]
async fn status_publish_refuses_a_production_row() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", true))
        .await;

    let error = case
        .service()
        .update_version_status("v1", "published", Some("alice"))
        .await
        .expect_err("a production row cannot be published");

    assert_eq!(
        error.to_string(),
        "Error updating version status: Only draft versions can be published. Current status: 'production'."
    );
    case.close().await;
}

#[tokio::test]
async fn status_publish_refuses_a_published_row() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "published", true)).await;

    let error = case
        .service()
        .update_version_status("v1", "published", Some("alice"))
        .await
        .expect_err("a published row cannot be published again");

    assert_eq!(
        error.to_string(),
        "Error updating version status: Only draft versions can be published. Current status: 'published'."
    );
    case.close().await;
}

#[tokio::test]
async fn status_rejects_an_unknown_target_before_reading_the_row() {
    let case = Case::start().await;

    let error = case
        .service()
        .update_version_status("absent", "archived", Some("alice"))
        .await
        .expect_err("the status is not a target");

    assert_eq!(
        error.to_string(),
        "Error updating version status: Invalid status 'archived'. Use 'published' or 'production'."
    );
    case.close().await;
}

#[tokio::test]
async fn status_reports_a_missing_row() {
    let case = Case::start().await;

    let error = case
        .service()
        .update_version_status("absent", "published", Some("alice"))
        .await
        .expect_err("the row is gone");

    assert_eq!(
        error.to_string(),
        "Error updating version status: Policy with ID absent not found"
    );
    case.close().await;
}

#[tokio::test]
async fn status_promote_demotes_the_old_production_row() {
    let case = Case::start().await;
    let mut old = row("v1", "shared", 1, "production", false);
    with_dates(&mut old, PUBLISHED_AT, PRODUCTION_AT);
    case.insert(old).await;
    case.insert(row("v2", "shared", 2, "published", true)).await;

    let updated = case
        .service()
        .update_version_status("v2", "production", Some("alice"))
        .await
        .expect("the published row is promoted");

    assert_eq!(updated.version_status, "production");
    assert_eq!(updated.production_at, Some(fixed_now()));
    assert_eq!(updated.published_at, None);
    assert_eq!(updated.updated_by.as_deref(), Some("alice"));
    let demoted = case.row("v1").await;
    assert_eq!(demoted.version_status.as_deref(), Some("published"));
    assert_eq!(
        demoted.published_at,
        Some(PUBLISHED_AT.parse().expect("a date"))
    );
    assert_eq!(
        demoted.production_at,
        Some(PRODUCTION_AT.parse().expect("a date"))
    );
    assert_eq!(demoted.updated_at, Some(fixed_now()));
    assert_eq!(demoted.updated_by.as_deref(), Some("alice"));
    // A status change never moves is_latest
    assert_eq!(demoted.is_latest, Some(false));
    case.close().await;
}

#[tokio::test]
async fn status_promote_replaces_the_registry_entry_with_the_database_policy() {
    let case = Case::start().await;
    case.with_config_policy("shared", config_policy("from config"));
    case.insert(row("v1", "shared", 1, "published", false))
        .await;

    let updated = case
        .service()
        .update_version_status("v1", "production", Some("alice"))
        .await
        .expect("the published row is promoted");

    assert_eq!(updated.version_status, "production");
    {
        let registry = case.registry();
        assert_eq!(registry.sources.get("shared"), Some(&PolicySource::Db));
        assert!(registry.config_policies.contains_key("shared"));
        let policy = registry.policies.get("shared").expect("the db policy");
        assert_promoted_policy(policy);
    }
    {
        let mut registry = case.registry();
        registry.remove_policy("shared");
        assert_eq!(registry.sources.get("shared"), Some(&PolicySource::Config));
        assert_eq!(
            registry.policies.get("shared"),
            Some(&config_policy("from config"))
        );
    }
    case.close().await;
}

#[tokio::test]
async fn status_promote_leaves_an_empty_condition_out_of_the_registry() {
    let case = Case::start().await;
    let mut stored = row("v1", "shared", 1, "published", false);
    stored.insert(
        String::from("condition"),
        JsonValue::Object(JsonObject::new()),
    );
    case.insert(stored).await;

    case.service()
        .update_version_status("v1", "production", Some("alice"))
        .await
        .expect("the row is promoted");

    let registry = case.registry();
    let policy = registry.policies.get("shared").expect("the db policy");
    assert_eq!(policy.condition, None);
    drop(registry);
    case.close().await;
}

#[tokio::test]
async fn status_promote_refuses_a_draft_row() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "draft", true)).await;

    let error = case
        .service()
        .update_version_status("v1", "production", Some("alice"))
        .await
        .expect_err("a draft cannot be promoted");

    assert_eq!(
        error.to_string(),
        "Error updating version status: Cannot promote draft directly to production. Publish the version first."
    );
    case.close().await;
}

#[tokio::test]
async fn status_promote_refuses_a_production_row() {
    let case = Case::start().await;
    case.insert(row("v1", "shared", 1, "production", true))
        .await;

    let error = case
        .service()
        .update_version_status("v1", "production", Some("alice"))
        .await
        .expect_err("a production row cannot be promoted");

    assert_eq!(
        error.to_string(),
        "Error updating version status: Only draft or published versions can be promoted to production. Current: 'production'."
    );
    case.close().await;
}

#[tokio::test]
async fn status_promote_keeps_the_database_write_when_the_registry_parse_fails() {
    let case = Case::start().await;
    register_config_and_db_policies(&case);
    case.insert(row("v1", "shared", 1, "production", false))
        .await;
    case.insert(broken_pipeline_row()).await;

    let error = case
        .service()
        .update_version_status("v2", "production", Some("alice"))
        .await
        .expect_err("the stored pipeline has no steps");

    assert!(
        error
            .to_string()
            .starts_with("Error updating version status: Invalid policy 'shared': "),
        "{error}"
    );
    assert_eq!(
        case.row("v2").await.version_status.as_deref(),
        Some("production")
    );
    assert_eq!(
        case.row("v1").await.version_status.as_deref(),
        Some("published")
    );
    {
        let registry = case.registry();
        // The database entry is removed before the parse runs, so the config policy is back
        assert_eq!(
            registry.policies.get("shared"),
            Some(&config_policy("from config"))
        );
        assert_eq!(registry.sources.get("shared"), Some(&PolicySource::Config));
    }
    case.close().await;
}

#[tokio::test]
async fn status_promote_keeps_a_condition_whose_model_is_null() {
    let case = Case::start().await;
    let mut stored = row("v1", "shared", 1, "published", false);
    stored.insert(
        String::from("condition"),
        JsonValue::Object(JsonObject::from([(String::from("model"), JsonValue::Null)])),
    );
    case.insert(stored).await;

    case.service()
        .update_version_status("v1", "production", Some("alice"))
        .await
        .expect("the row is promoted");

    let registry = case.registry();
    let policy = registry.policies.get("shared").expect("the db policy");
    assert_eq!(policy.condition, Some(PolicyCondition { model: None }));
    drop(registry);
    case.close().await;
}

#[tokio::test]
async fn status_reports_a_database_failure_with_its_prefix() {
    let case = Case::start().await;
    case.drop_policy_table().await;

    let error = case
        .service()
        .update_version_status("v1", "published", Some("alice"))
        .await
        .expect_err("the table is gone");

    assert_eq!(
        error.to_string(),
        "Error updating version status: the database statement failed"
    );
    case.close().await;
}
