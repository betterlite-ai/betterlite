use axum::http::StatusCode;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::records::JsonObject;
use betterlite_policy::records::attachment::PolicyAttachmentListResponse;
use betterlite_policy::records::db::PolicyListDBResponse;
use betterlite_policy::registry::{PolicyRegistry, PolicySource};
use betterlite_policy::values::PolicyAttachment;
use rstest::rstest;

use super::attachment_rows::{attachment_seed, insert_attachment_row};
use super::rows::{insert_policy_row, policy_seed};
use super::support::{
    call, config_attachment, config_attachments, config_registry, get, pg_state,
    pg_state_without_database, raw_policy, raw_policy_with_condition_and_pipeline, with_database,
};

#[tokio::test]
async fn config_policy_list_row_carries_description_and_guardrail_lists() {
    let mut policy = raw_policy("inherits from base", &["g1"], &["g2"]);
    policy.inherit = Some("base".to_owned());
    let registry = config_registry(vec![("cfg", policy)]);
    let state = pg_state_without_database(registry, AttachmentRegistry::default());
    let (status, body): (StatusCode, PolicyListDBResponse) =
        call(state, get("/policies/list"), Some("user-1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.total_count, 1);
    let row = &body.policies[0];
    assert_eq!(row.policy_id, "cfg");
    assert_eq!(row.policy_name, "cfg");
    assert_eq!(row.version_number, 1_i32);
    assert_eq!(row.version_status, "production");
    assert!(row.is_latest);
    assert_eq!(row.inherit.as_deref(), Some("base"));
    assert_eq!(row.description.as_deref(), Some("inherits from base"));
    assert_eq!(row.guardrails_add, ["g1"]);
    assert_eq!(row.guardrails_remove, ["g2"]);
    assert_eq!(row.condition, None);
    assert_eq!(row.pipeline, None);
    assert_eq!(row.created_at, None);
    assert_eq!(row.updated_at, None);
    assert_eq!(row.created_by, None);
    assert_eq!(row.updated_by, None);
    assert_eq!(row.definition_location, PolicySource::Config);
}

#[tokio::test]
async fn config_policy_list_row_dumps_condition_and_pipeline() {
    let registry = config_registry(vec![("piped", raw_policy_with_condition_and_pipeline())]);
    let state = pg_state_without_database(registry, AttachmentRegistry::default());
    let (status, body): (StatusCode, PolicyListDBResponse) =
        call(state, get("/policies/list"), Some("user-1")).await;
    assert_eq!(status, StatusCode::OK);
    let row = &body.policies[0];
    let condition =
        serde_json::from_str::<JsonObject>(r#"{"model":"gpt-4o"}"#).expect("a JSON object");
    let pipeline = serde_json::from_str::<JsonObject>(
        r#"{"mode":"pre_call","steps":[{"guardrail":"pii","on_fail":"block","on_pass":"next","on_error":null,"pass_data":false,"modify_response_message":null}]}"#,
    )
    .expect("a JSON object");
    assert_eq!(row.policy_name, "piped");
    assert_eq!(row.description.as_deref(), Some("desc"));
    assert_eq!(row.condition, Some(condition));
    assert_eq!(row.pipeline, Some(pipeline));
    assert_eq!(row.definition_location, PolicySource::Config);
}

#[tokio::test]
async fn config_policy_rows_are_listed_for_a_production_query() {
    let registry = config_registry(vec![("cfg", raw_policy("desc", &[], &[]))]);
    let state = pg_state_without_database(registry, AttachmentRegistry::default());
    let (status, body): (StatusCode, PolicyListDBResponse) = call(
        state,
        get("/policies/list?version_status=production"),
        Some("user-1"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.total_count, 1);
    assert_eq!(body.policies[0].policy_name, "cfg");
}

#[rstest]
#[case::draft("draft")]
#[case::published("published")]
#[case::unknown("bogus")]
#[tokio::test]
async fn config_policy_rows_are_omitted_for_another_status(#[case] version_status: &str) {
    let registry = config_registry(vec![("cfg", raw_policy("desc", &[], &[]))]);
    let state = pg_state_without_database(registry, AttachmentRegistry::default());
    let uri = format!("/policies/list?version_status={version_status}");
    let (status, body): (StatusCode, PolicyListDBResponse) =
        call(state, get(&uri), Some("user-1")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.policies.is_empty());
    assert_eq!(body.total_count, 0);
}

#[tokio::test]
async fn config_policy_row_is_hidden_by_a_production_database_row() {
    with_database(|database| async move {
        insert_policy_row(&database, &policy_seed("pol-1", "cfg")).await;
        let registry = config_registry(vec![("cfg", raw_policy("desc", &[], &[]))]);
        let state = pg_state(&database, registry, AttachmentRegistry::default());
        let (status, body): (StatusCode, PolicyListDBResponse) =
            call(state, get("/policies/list"), Some("user-1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.total_count, 1);
        assert_eq!(body.policies[0].policy_id, "pol-1");
        assert_eq!(body.policies[0].definition_location, PolicySource::Db);
    })
    .await;
}

#[tokio::test]
async fn config_policy_row_is_listed_beside_a_draft_database_row() {
    with_database(|database| async move {
        let mut seed = policy_seed("pol-1", "cfg");
        seed.version_status = "draft";
        insert_policy_row(&database, &seed).await;
        let registry = config_registry(vec![("cfg", raw_policy("desc", &[], &[]))]);
        let state = pg_state(&database, registry, AttachmentRegistry::default());
        let (status, body): (StatusCode, PolicyListDBResponse) =
            call(state, get("/policies/list"), Some("user-1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.total_count, 2);
        let statuses = body
            .policies
            .iter()
            .map(|policy| policy.version_status.as_str())
            .collect::<Vec<_>>();
        assert_eq!(statuses, ["draft", "production"]);
        let locations = body
            .policies
            .iter()
            .map(|policy| policy.definition_location)
            .collect::<Vec<_>>();
        assert_eq!(locations, [PolicySource::Db, PolicySource::Config]);
    })
    .await;
}

#[tokio::test]
async fn config_attachment_rows_use_config_index_ids() {
    let attachments = config_attachments(vec![
        config_attachment("p1", Some(vec!["team-a".to_owned()])),
        config_attachment("p2", None),
    ]);
    let state = pg_state_without_database(PolicyRegistry::default(), attachments);
    let (status, body): (StatusCode, PolicyAttachmentListResponse) =
        call(state, get("/policies/attachments/list"), Some("user-1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.total_count, 2);
    let ids = body
        .attachments
        .iter()
        .map(|attachment| attachment.attachment_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["config-0", "config-1"]);
    let second = &body.attachments[1];
    assert_eq!(second.attachment_id, "config-1");
    assert_eq!(second.scope, None);
    assert!(second.teams.is_empty());
    assert!(second.keys.is_empty());
    assert!(second.models.is_empty());
    assert!(second.tags.is_empty());
    assert_eq!(second.priority, Some(7_i32));
    assert!(second.default);
    assert_eq!(second.definition_location, PolicySource::Config);
}

#[tokio::test]
async fn config_attachment_row_copies_every_configured_field() {
    let detailed = PolicyAttachment {
        policy: "p1".to_owned(),
        scope: Some("team-a".to_owned()),
        teams: Some(vec!["team-a".to_owned()]),
        keys: Some(vec!["key-a".to_owned()]),
        models: Some(vec!["model-a".to_owned()]),
        tags: Some(vec!["tag-a".to_owned()]),
        priority: Some(8_i32),
        default: false,
    };
    let attachments = config_attachments(vec![detailed]);
    let state = pg_state_without_database(PolicyRegistry::default(), attachments);
    let (status, body): (StatusCode, PolicyAttachmentListResponse) =
        call(state, get("/policies/attachments/list"), Some("user-1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.total_count, 1);
    let row = &body.attachments[0];
    assert_eq!(row.attachment_id, "config-0");
    assert_eq!(row.policy_name, "p1");
    assert_eq!(row.scope.as_deref(), Some("team-a"));
    assert_eq!(row.teams, ["team-a"]);
    assert_eq!(row.keys, ["key-a"]);
    assert_eq!(row.models, ["model-a"]);
    assert_eq!(row.tags, ["tag-a"]);
    assert_eq!(row.priority, Some(8_i32));
    assert!(!row.default);
    assert_eq!(row.definition_location, PolicySource::Config);
    assert_eq!(row.created_at, None);
    assert_eq!(row.updated_at, None);
    assert_eq!(row.created_by, None);
    assert_eq!(row.updated_by, None);
}

#[tokio::test]
async fn config_attachment_rows_follow_database_rows() {
    with_database(|database| async move {
        insert_attachment_row(&database, &attachment_seed("att-1", "p1")).await;
        let attachments = config_attachments(vec![config_attachment("p2", None)]);
        let state = pg_state(&database, PolicyRegistry::default(), attachments);
        let (status, body): (StatusCode, PolicyAttachmentListResponse) =
            call(state, get("/policies/attachments/list"), Some("user-1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.total_count, 2);
        let ids = body
            .attachments
            .iter()
            .map(|attachment| attachment.attachment_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["att-1", "config-0"]);
        let locations = body
            .attachments
            .iter()
            .map(|attachment| attachment.definition_location)
            .collect::<Vec<_>>();
        assert_eq!(locations, [PolicySource::Db, PolicySource::Config]);
    })
    .await;
}
