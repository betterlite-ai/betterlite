use axum::http::{Method, StatusCode};
use betterlite_db::policy_persistence::Deletion;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::records::attachment::{
    PolicyAttachmentDBResponse, PolicyAttachmentListResponse,
};
use betterlite_policy::registry::{PolicyRegistry, PolicySource};
use rstest::rstest;

use super::attachment_rows::{attachment_seed, insert_attachment_row};
use super::rows::{insert_policy_row, policy_seed};
use super::support::{
    ErrorDetail, ErrorEnvelope, ValidationDetail, call, get, pg_state, pg_state_without_database,
    scope_state, send, with_database,
};

#[tokio::test]
async fn attachment_create_attachment_returns_the_stored_row() {
    with_database(|database| async move {
        insert_policy_row(&database, &policy_seed("pol-1", "p1")).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, PolicyAttachmentDBResponse) = call(
            state,
            send(
                Method::POST,
                "/policies/attachments",
                r#"{"policy_name":"p1","scope":"team","teams":["platform"],"priority":5,"default":true}"#,
            ),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.attachment_id.is_empty());
        assert_eq!(body.policy_name, "p1");
        assert_eq!(body.scope.as_deref(), Some("team"));
        assert_eq!(body.teams, ["platform"]);
        assert!(body.keys.is_empty());
        assert!(body.models.is_empty());
        assert!(body.tags.is_empty());
        assert_eq!(body.priority, Some(5_i32));
        assert!(body.default);
        assert_eq!(body.created_by.as_deref(), Some("user-1"));
        assert_eq!(body.updated_by.as_deref(), Some("user-1"));
        assert_eq!(body.definition_location, PolicySource::Db);
    })
    .await;
}

#[rstest]
#[case::draft("draft")]
#[case::published("published")]
#[tokio::test]
async fn attachment_create_attachment_requires_a_production_policy(#[case] version_status: &str) {
    with_database(|database| async move {
        let mut seed = policy_seed("pol-1", "p1");
        seed.version_status = version_status;
        insert_policy_row(&database, &seed).await;
        let state = scope_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) = call(
            state,
            send(
                Method::POST,
                "/policies/attachments",
                r#"{"policy_name":"p1","teams":["missing-team"]}"#,
            ),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body.detail,
            "Policy 'p1' not found. Create the policy first."
        );
    })
    .await;
}

#[tokio::test]
async fn attachment_create_attachment_checks_the_policy_before_the_scope() {
    with_database(|database| async move {
        let state = scope_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) = call(
            state,
            send(
                Method::POST,
                "/policies/attachments",
                r#"{"policy_name":"ghost","teams":["missing-team"]}"#,
            ),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            body.detail,
            "Policy 'ghost' not found. Create the policy first."
        );
    })
    .await;
}

#[tokio::test]
async fn attachment_create_attachment_answers_400_with_the_scope_errors() {
    with_database(|database| async move {
        insert_policy_row(&database, &policy_seed("pol-1", "p1")).await;
        let state = scope_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) = call(
            state,
            send(
                Method::POST,
                "/policies/attachments",
                r#"{"policy_name":"p1","teams":["team-a"],"keys":["key-a"],"models":["model-a"]}"#,
            ),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body.detail,
            concat!(
                "Team 'team-a' does not exist. Reference an existing team or use a wildcard pattern (e.g. 'team-a*') to match by prefix.",
                " | ",
                "Key 'key-a' does not exist. Reference an existing key or use a wildcard pattern (e.g. 'key-a*') to match by prefix.",
                " | ",
                "Model 'model-a' does not exist. Reference an existing model or use a wildcard pattern (e.g. 'model-a*') to match by prefix.",
            )
        );
    })
    .await;
}

#[tokio::test]
async fn attachment_create_attachment_accepts_wildcards_and_tags() {
    with_database(|database| async move {
        insert_policy_row(&database, &policy_seed("pol-1", "p1")).await;
        let state = scope_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, PolicyAttachmentDBResponse) = call(
            state,
            send(
                Method::POST,
                "/policies/attachments",
                r#"{"policy_name":"p1","teams":["team-*"],"keys":["key-*"],"models":["model-*"],"tags":["tag-a"]}"#,
            ),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.teams, ["team-*"]);
        assert_eq!(body.keys, ["key-*"]);
        assert_eq!(body.models, ["model-*"]);
        assert_eq!(body.tags, ["tag-a"]);
        assert_eq!(body.priority, None);
        assert!(!body.default);
    })
    .await;
}

#[tokio::test]
async fn attachment_list_returns_database_rows_newest_first() {
    with_database(|database| async move {
        let mut older = attachment_seed("att-old", "p1");
        older.created_at = "2024-01-01 00:00:00";
        insert_attachment_row(&database, &older).await;
        let mut newer = attachment_seed("att-new", "p1");
        newer.created_at = "2024-01-02 00:00:00";
        insert_attachment_row(&database, &newer).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, PolicyAttachmentListResponse) =
            call(state, get("/policies/attachments/list"), Some("user-1")).await;
        assert_eq!(status, StatusCode::OK);
        let ids = body
            .attachments
            .iter()
            .map(|attachment| attachment.attachment_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["att-new", "att-old"]);
        assert_eq!(body.total_count, 2);
    })
    .await;
}

#[tokio::test]
async fn attachment_list_works_without_a_database() {
    let state = pg_state_without_database(PolicyRegistry::default(), AttachmentRegistry::default());
    let (status, body): (StatusCode, PolicyAttachmentListResponse) =
        call(state, get("/policies/attachments/list"), Some("user-1")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.attachments.is_empty());
    assert_eq!(body.total_count, 0);
}

#[tokio::test]
async fn attachment_get_attachment_returns_the_stored_row() {
    with_database(|database| async move {
        let mut seed = attachment_seed("att-1", "p1");
        seed.teams = &["team-a"];
        seed.priority = Some(7_i32);
        seed.default = true;
        insert_attachment_row(&database, &seed).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, PolicyAttachmentDBResponse) =
            call(state, get("/policies/attachments/att-1"), Some("user-1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.attachment_id, "att-1");
        assert_eq!(body.policy_name, "p1");
        assert_eq!(body.scope, None);
        assert_eq!(body.teams, ["team-a"]);
        assert_eq!(body.priority, Some(7_i32));
        assert!(body.default);
        assert_eq!(body.definition_location, PolicySource::Db);
    })
    .await;
}

#[tokio::test]
async fn attachment_get_attachment_answers_500_when_the_attachment_table_is_missing() {
    with_database(|database| async move {
        database
            .execute(r#"DROP TABLE "LiteLLM_PolicyAttachmentTable""#)
            .await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) =
            call(state, get("/policies/attachments/att-1"), Some("user-1")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.detail, "Error getting attachment from DB: db error");
    })
    .await;
}

#[tokio::test]
async fn attachment_get_attachment_answers_404_for_a_missing_row() {
    with_database(|database| async move {
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) =
            call(state, get("/policies/attachments/att-9"), Some("user-1")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body.detail, "Attachment with ID att-9 not found");
    })
    .await;
}

#[tokio::test]
async fn attachment_delete_attachment_returns_the_message() {
    with_database(|database| async move {
        insert_attachment_row(&database, &attachment_seed("att-1", "p1")).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, Deletion) = call(
            state,
            send(Method::DELETE, "/policies/attachments/att-1", ""),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.message, "Attachment att-1 deleted successfully");
        assert_eq!(body.warning, None);
        let second_state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (second_status, second_body): (StatusCode, ErrorDetail) = call(
            second_state,
            get("/policies/attachments/att-1"),
            Some("user-1"),
        )
        .await;
        assert_eq!(second_status, StatusCode::NOT_FOUND);
        assert_eq!(second_body.detail, "Attachment with ID att-1 not found");
    })
    .await;
}

#[tokio::test]
async fn attachment_delete_attachment_answers_404_for_a_missing_row() {
    with_database(|database| async move {
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) = call(
            state,
            send(Method::DELETE, "/policies/attachments/att-9", ""),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body.detail, "Attachment with ID att-9 not found");
    })
    .await;
}

#[rstest]
#[case::create(Method::POST, "/policies/attachments", r#"{"policy_name":"p1"}"#)]
#[case::get(Method::GET, "/policies/attachments/att-1", "")]
#[case::delete(Method::DELETE, "/policies/attachments/att-1", "")]
#[tokio::test]
async fn attachment_database_routes_answer_500_without_a_database(
    #[case] method: Method,
    #[case] uri: &str,
    #[case] body: &str,
) {
    let state = pg_state_without_database(PolicyRegistry::default(), AttachmentRegistry::default());
    let (status, reply): (StatusCode, ErrorDetail) =
        call(state, send(method, uri, body), Some("user-1")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(reply.detail, "Database not connected");
}

#[tokio::test]
async fn attachment_invalid_body_answers_422_before_the_database_check() {
    let state = pg_state_without_database(PolicyRegistry::default(), AttachmentRegistry::default());
    let (status, reply): (StatusCode, ValidationDetail) = call(
        state,
        send(Method::POST, "/policies/attachments", "{}"),
        Some("user-1"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.detail.len(), 1);
    assert_eq!(reply.detail[0].issue_type, "missing");
    assert_eq!(reply.detail[0].msg, "Field required");
}

#[rstest]
#[case::list(Method::GET, "/policies/attachments/list", "")]
#[case::create(Method::POST, "/policies/attachments", r#"{"policy_name":"p1"}"#)]
#[case::get(Method::GET, "/policies/attachments/att-1", "")]
#[case::delete(Method::DELETE, "/policies/attachments/att-1", "")]
#[tokio::test]
async fn attachment_routes_require_a_caller(
    #[case] method: Method,
    #[case] uri: &str,
    #[case] body: &str,
) {
    let state = pg_state_without_database(PolicyRegistry::default(), AttachmentRegistry::default());
    let (status, reply): (StatusCode, ErrorEnvelope) =
        call(state, send(method, uri, body), None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(reply.error.message, "the API key is not valid");
    assert_eq!(reply.error.error_type, "auth_error");
    assert_eq!(reply.error.code, "401");
}
