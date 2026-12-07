use axum::http::{Method, StatusCode};
use betterlite_db::policy_persistence::Deletion;
use betterlite_policy::attachment::AttachmentRegistry;
use betterlite_policy::records::db::{PolicyDBResponse, PolicyListDBResponse};
use betterlite_policy::registry::{PolicyRegistry, PolicySource};
use rstest::rstest;

use super::rows::{insert_policy_row, policy_seed};
use super::support::{
    ErrorDetail, ErrorEnvelope, LocationPart, ResolvedReply, ValidationDetail, call, get, pg_state,
    pg_state_without_database, send, with_database,
};

const NONE_PROMOTED: &str = "Production version was deleted. No other version was promoted. Promote another version to production if this policy should remain active.";

#[tokio::test]
async fn policy_create_policy_returns_the_stored_row() {
    with_database(|database| async move {
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, PolicyDBResponse) = call(
            state,
            send(
                Method::POST,
                "/policies",
                r#"{"policy_name":"p1","description":"first","guardrails_add":["zeta","alpha"]}"#,
            ),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(!body.policy_id.is_empty());
        assert_eq!(body.policy_name, "p1");
        assert_eq!(body.version_number, 1_i32);
        assert_eq!(body.version_status, "production");
        assert!(body.is_latest);
        assert_eq!(body.description.as_deref(), Some("first"));
        assert_eq!(body.guardrails_add, ["zeta", "alpha"]);
        assert!(body.guardrails_remove.is_empty());
        assert_eq!(body.created_by.as_deref(), Some("user-1"));
        assert_eq!(body.updated_by.as_deref(), Some("user-1"));
        assert_eq!(body.definition_location, PolicySource::Db);
    })
    .await;
}

#[tokio::test]
async fn policy_create_policy_answers_400_for_a_duplicate_name() {
    with_database(|database| async move {
        insert_policy_row(&database, &policy_seed("pol-1", "p1")).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) = call(
            state,
            send(Method::POST, "/policies", r#"{"policy_name":"p1"}"#),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body.detail, "Policy with name 'p1' already exists");
    })
    .await;
}

#[tokio::test]
async fn policy_create_policy_answers_500_for_an_invalid_pipeline() {
    with_database(|database| async move {
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) = call(
            state,
            send(
                Method::POST,
                "/policies",
                r#"{"policy_name":"p1","pipeline":{"mode":"pre_call","steps":[]}}"#,
            ),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body.detail,
            "Error adding policy to DB: List should have at least 1 item after validation, not 0"
        );
    })
    .await;
}

#[tokio::test]
async fn policy_get_policy_returns_the_stored_row() {
    with_database(|database| async move {
        insert_policy_row(&database, &policy_seed("pol-1", "p1")).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, PolicyDBResponse) =
            call(state, get("/policies/pol-1"), Some("user-1")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.policy_id, "pol-1");
        assert_eq!(body.policy_name, "p1");
        assert_eq!(body.version_status, "production");
        assert!(body.is_latest);
        assert!(body.guardrails_add.is_empty());
        assert_eq!(body.definition_location, PolicySource::Db);
    })
    .await;
}

#[tokio::test]
async fn policy_get_policy_answers_500_when_the_policy_table_is_missing() {
    with_database(|database| async move {
        database
            .execute(r#"DROP TABLE "LiteLLM_PolicyTable""#)
            .await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) =
            call(state, get("/policies/pol-1"), Some("user-1")).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(body.detail, "Error getting policy from DB: db error");
    })
    .await;
}

#[tokio::test]
async fn policy_get_policy_answers_404_for_a_missing_row() {
    with_database(|database| async move {
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) =
            call(state, get("/policies/pol-9"), Some("user-1")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body.detail, "Policy with ID pol-9 not found");
    })
    .await;
}

#[tokio::test]
async fn policy_update_policy_updates_a_draft_row() {
    with_database(|database| async move {
        let mut seed = policy_seed("pol-1", "p1");
        seed.version_status = "draft";
        insert_policy_row(&database, &seed).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, PolicyDBResponse) = call(
            state,
            send(
                Method::PUT,
                "/policies/pol-1",
                r#"{"description":"changed","guardrails_add":["g1"]}"#,
            ),
            Some("user-2"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.description.as_deref(), Some("changed"));
        assert_eq!(body.guardrails_add, ["g1"]);
        assert_eq!(body.updated_by.as_deref(), Some("user-2"));
        assert_eq!(body.version_status, "draft");
    })
    .await;
}

#[rstest]
#[case::production("production")]
#[case::published("published")]
#[tokio::test]
async fn policy_update_policy_answers_400_for_a_non_draft_row(#[case] version_status: &str) {
    with_database(|database| async move {
        let mut seed = policy_seed("pol-1", "p1");
        seed.version_status = version_status;
        insert_policy_row(&database, &seed).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) = call(
            state,
            send(Method::PUT, "/policies/pol-1", "{}"),
            Some("user-2"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body.detail,
            "Only draft versions can be updated. Publish or create a new version to change published/production."
        );
    })
    .await;
}

#[tokio::test]
async fn policy_update_policy_answers_404_for_a_missing_row() {
    with_database(|database| async move {
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) = call(
            state,
            send(Method::PUT, "/policies/pol-9", "{}"),
            Some("user-2"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body.detail, "Policy with ID pol-9 not found");
    })
    .await;
}

#[tokio::test]
async fn policy_delete_policy_returns_the_message_and_the_warning() {
    with_database(|database| async move {
        insert_policy_row(&database, &policy_seed("pol-1", "p1")).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, Deletion) = call(
            state,
            send(Method::DELETE, "/policies/pol-1", ""),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.message, "Policy pol-1 deleted successfully");
        assert_eq!(body.warning.as_deref(), Some(NONE_PROMOTED));
    })
    .await;
}

#[tokio::test]
async fn policy_delete_policy_leaves_no_warning_for_a_draft_row() {
    with_database(|database| async move {
        let mut seed = policy_seed("pol-1", "p1");
        seed.version_status = "draft";
        insert_policy_row(&database, &seed).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, Deletion) = call(
            state,
            send(Method::DELETE, "/policies/pol-1", ""),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.message, "Policy pol-1 deleted successfully");
        assert_eq!(body.warning, None);
    })
    .await;
}

#[tokio::test]
async fn policy_delete_policy_answers_404_for_a_missing_row() {
    with_database(|database| async move {
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) = call(
            state,
            send(Method::DELETE, "/policies/pol-9", ""),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body.detail, "Policy with ID pol-9 not found");
    })
    .await;
}

#[tokio::test]
async fn policy_resolved_guardrails_returns_the_sorted_list() {
    with_database(|database| async move {
        let mut seed = policy_seed("pol-1", "p1");
        seed.guardrails_add = &["zeta", "alpha", "beta"];
        seed.guardrails_remove = &["beta"];
        insert_policy_row(&database, &seed).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ResolvedReply) = call(
            state,
            get("/policies/pol-1/resolved-guardrails"),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.policy_id, "pol-1");
        assert_eq!(body.policy_name, "p1");
        assert_eq!(body.resolved_guardrails, ["alpha", "zeta"]);
    })
    .await;
}

#[tokio::test]
async fn policy_resolved_guardrails_follows_the_inheritance_chain() {
    with_database(|database| async move {
        let mut parent = policy_seed("pol-base", "base");
        parent.guardrails_add = &["inherited"];
        insert_policy_row(&database, &parent).await;
        let mut child = policy_seed("pol-child", "child");
        child.inherit = Some("base");
        child.guardrails_add = &["own"];
        insert_policy_row(&database, &child).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ResolvedReply) = call(
            state,
            get("/policies/pol-child/resolved-guardrails"),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body.policy_name, "child");
        assert_eq!(body.resolved_guardrails, ["inherited", "own"]);
    })
    .await;
}

#[tokio::test]
async fn policy_resolved_guardrails_answers_404_for_a_missing_row() {
    with_database(|database| async move {
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) = call(
            state,
            get("/policies/pol-9/resolved-guardrails"),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body.detail, "Policy with ID pol-9 not found");
    })
    .await;
}

#[tokio::test]
async fn policy_resolved_guardrails_answers_500_for_an_unparsable_policy() {
    with_database(|database| async move {
        insert_policy_row(&database, &policy_seed("pol-1", "good")).await;
        let mut bad = policy_seed("pol-2", "bad");
        bad.pipeline = Some(r#"{"mode":"pre_call","steps":[]}"#);
        insert_policy_row(&database, &bad).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, ErrorDetail) = call(
            state,
            get("/policies/pol-1/resolved-guardrails"),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            body.detail,
            "Error resolving guardrails from DB: Invalid policy 'bad': List should have at least 1 item after validation, not 0"
        );
    })
    .await;
}

#[tokio::test]
async fn policy_list_returns_database_rows_newest_first() {
    with_database(|database| async move {
        let mut older = policy_seed("pol-old", "old");
        older.created_at = "2024-01-01 00:00:00";
        insert_policy_row(&database, &older).await;
        let mut newer = policy_seed("pol-new", "new");
        newer.created_at = "2024-01-02 00:00:00";
        insert_policy_row(&database, &newer).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, PolicyListDBResponse) =
            call(state, get("/policies/list"), Some("user-1")).await;
        assert_eq!(status, StatusCode::OK);
        let names = body
            .policies
            .iter()
            .map(|policy| policy.policy_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["new", "old"]);
        assert_eq!(body.total_count, 2);
    })
    .await;
}

#[tokio::test]
async fn policy_list_filters_by_version_status() {
    with_database(|database| async move {
        insert_policy_row(&database, &policy_seed("pol-1", "p1")).await;
        let mut draft = policy_seed("pol-2", "p2");
        draft.version_status = "draft";
        insert_policy_row(&database, &draft).await;
        let state = pg_state(
            &database,
            PolicyRegistry::default(),
            AttachmentRegistry::default(),
        );
        let (status, body): (StatusCode, PolicyListDBResponse) = call(
            state,
            get("/policies/list?version_status=draft"),
            Some("user-1"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let names = body
            .policies
            .iter()
            .map(|policy| policy.policy_name.as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["p2"]);
        assert_eq!(body.total_count, 1);
    })
    .await;
}

#[tokio::test]
async fn policy_list_works_without_a_database() {
    let state = pg_state_without_database(PolicyRegistry::default(), AttachmentRegistry::default());
    let (status, body): (StatusCode, PolicyListDBResponse) =
        call(state, get("/policies/list"), Some("user-1")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.policies.is_empty());
    assert_eq!(body.total_count, 0);
}

#[rstest]
#[case::create(Method::POST, "/policies", r#"{"policy_name":"p1"}"#)]
#[case::get(Method::GET, "/policies/pol-1", "")]
#[case::update(Method::PUT, "/policies/pol-1", "{}")]
#[case::delete(Method::DELETE, "/policies/pol-1", "")]
#[case::resolved(Method::GET, "/policies/pol-1/resolved-guardrails", "")]
#[tokio::test]
async fn policy_database_routes_answer_500_without_a_database(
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
async fn policy_invalid_body_answers_422_before_the_database_check() {
    let state = pg_state_without_database(PolicyRegistry::default(), AttachmentRegistry::default());
    let (status, reply): (StatusCode, ValidationDetail) =
        call(state, send(Method::POST, "/policies", "{}"), Some("user-1")).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.detail.len(), 1);
    assert_eq!(reply.detail[0].issue_type, "missing");
    assert_eq!(reply.detail[0].msg, "Field required");
    assert_eq!(
        reply.detail[0].loc,
        [
            LocationPart::Field("body".to_owned()),
            LocationPart::Field("policy_name".to_owned()),
        ]
    );
}

#[tokio::test]
async fn policy_put_invalid_body_answers_422_before_the_database_check() {
    let state = pg_state_without_database(PolicyRegistry::default(), AttachmentRegistry::default());
    let (status, reply): (StatusCode, ValidationDetail) = call(
        state,
        send(Method::PUT, "/policies/pol-1", r#"{"guardrails_add":"g1"}"#),
        Some("user-1"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(reply.detail.len(), 1);
    assert_eq!(reply.detail[0].issue_type, "value_error");
    assert_eq!(
        reply.detail[0].msg,
        "invalid type: string \"g1\", expected a sequence at line 1 column 22"
    );
    assert_eq!(
        reply.detail[0].loc,
        [
            LocationPart::Field("body".to_owned()),
            LocationPart::Field("guardrails_add".to_owned()),
        ]
    );
}

#[rstest]
#[case::list(Method::GET, "/policies/list", "")]
#[case::create(Method::POST, "/policies", r#"{"policy_name":"p1"}"#)]
#[case::get(Method::GET, "/policies/pol-1", "")]
#[case::update(Method::PUT, "/policies/pol-1", "{}")]
#[case::delete(Method::DELETE, "/policies/pol-1", "")]
#[case::resolved(Method::GET, "/policies/pol-1/resolved-guardrails", "")]
#[tokio::test]
async fn policy_routes_require_a_caller(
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
