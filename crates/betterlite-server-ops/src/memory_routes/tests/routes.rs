use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_error::envelope::DetailBody;
use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;

use super::fakes::{Call, FakeTable, Write, member, routes_over, row, send, without_database};
use crate::memory_routes::table::{MemoryPage, NewMemory};

const NOTE: &str = r#"{"key":"note","value":"remember"}"#;
const GLOBAL_500: &str =
    r#"{"error":{"message":"Internal server error","type":"internal_server_error"}}"#;

#[rstest]
#[case::create_no_database("POST", "/v1/memory", NOTE)]
#[case::get_nested_key_no_database("GET", "/v1/memory/a/b/c", "")]
#[case::put_without_fields_no_database("PUT", "/v1/memory/a", "{}")]
#[case::delete_no_database("DELETE", "/v1/memory/a", "")]
#[case::list_no_database("GET", "/v1/memory?key_prefix=a", "")]
#[tokio::test]
async fn valid_requests_without_a_database_are_the_db_500(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] body: &str,
) {
    let (status, text) = send(
        &without_database(),
        method,
        uri,
        body,
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let expected = DetailBody {
        detail: CommonProxyErrors::DbNotConnectedError.as_str(),
    };
    assert_eq!(text, serde_json::to_string(&expected).unwrap());
}

#[rstest]
#[case::create_missing_value(
    "POST",
    "/v1/memory",
    r#"{"key":"note"}"#,
    StatusCode::UNPROCESSABLE_ENTITY,
    r#"{"detail":[{"type":"missing","loc":["body","value"],"msg":"Field required"}]}"#
)]
#[case::put_missing_body(
    "PUT",
    "/v1/memory/a",
    "",
    StatusCode::UNPROCESSABLE_ENTITY,
    r#"{"detail":[{"type":"missing","loc":["body"],"msg":"Field required"}]}"#
)]
#[case::list_page_size_too_large(
    "GET",
    "/v1/memory?page_size=501",
    "",
    StatusCode::UNPROCESSABLE_ENTITY,
    r#"{"detail":[{"type":"less_than_equal","loc":["query","page_size"],"msg":"Input should be less than or equal to 500"}]}"#
)]
#[case::list_page_zero_and_size_zero(
    "GET",
    "/v1/memory?page=0&page_size=0",
    "",
    StatusCode::UNPROCESSABLE_ENTITY,
    r#"{"detail":[{"type":"greater_than_equal","loc":["query","page"],"msg":"Input should be greater than or equal to 1"},{"type":"greater_than_equal","loc":["query","page_size"],"msg":"Input should be greater than or equal to 1"}]}"#
)]
#[tokio::test]
async fn validation_runs_before_the_database_check(
    #[case] method: &str,
    #[case] uri: &str,
    #[case] body: &str,
    #[case] status: StatusCode,
    #[case] expected: &str,
) {
    let (answered, text) = send(
        &without_database(),
        method,
        uri,
        body,
        Some(master_caller()),
    )
    .await;
    assert_eq!(answered, status);
    assert_eq!(text, expected);
}

#[rstest]
#[case::create_no_key("POST", "/v1/memory", NOTE)]
#[case::get_no_key("GET", "/v1/memory/a/b", "")]
#[case::list_no_key("GET", "/v1/memory?page_size=501", "")]
#[tokio::test]
async fn no_resolved_key_is_a_401(#[case] method: &str, #[case] uri: &str, #[case] body: &str) {
    let table = Arc::new(FakeTable::seen(Vec::new()));
    let (status, text) = send(&routes_over(&table), method, uri, body, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(text.contains(r#""type":"auth_error""#), "{text}");
    assert_eq!(table.calls(), Vec::new());
}

#[tokio::test]
async fn nested_key_reaches_the_scoped_lookup() {
    let table = Arc::new(FakeTable::seen(vec![Some(row(
        "mem-1",
        "team/notes/today",
        Some("alice"),
        None,
    ))]));
    let (status, text) = send(
        &routes_over(&table),
        "GET",
        "/v1/memory/team/notes/today",
        "",
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        text,
        r#"{"memory_id":"mem-1","key":"team/notes/today","value":"stored","metadata":null,"user_id":"alice","team_id":null,"created_at":null,"created_by":null,"updated_at":null,"updated_by":null}"#
    );
    let calls = table.calls();
    let [Call::Lookup(filter)] = calls.as_slice() else {
        panic!("the lookup is the only call");
    };
    assert_eq!(
        serde_json::to_string(filter).unwrap(),
        r#"{"key":"team/notes/today"}"#
    );
}

#[tokio::test]
async fn invisible_key_is_a_404() {
    let table = Arc::new(FakeTable::seen(vec![None]));
    let (status, text) = send(
        &routes_over(&table),
        "GET",
        "/v1/memory/k",
        "",
        Some(member("alice", "team-a")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(text, r#"{"detail":"Memory with key 'k' not found"}"#);
}

#[rstest]
#[case::get_lookup("GET")]
#[case::delete_lookup("DELETE")]
#[tokio::test]
async fn lookup_failure_reaches_the_global_handler(#[case] method: &str) {
    let mut fake = FakeTable::seen(Vec::new());
    fake.reads_fail = true;
    let table = Arc::new(fake);
    let (status, text) = send(
        &routes_over(&table),
        method,
        "/v1/memory/k",
        "",
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(text, GLOBAL_500);
}

#[rstest]
#[case::member_search(
    Some(member("alice", "team-a")),
    "search=notes",
    r#"{"AND":[{"OR":[{"key":{"startsWith":"notes"}},{"memory_id":"notes"}]},{"OR":[{"user_id":"alice"},{"team_id":"team-a"}]}]}"#
)]
#[case::member_without_key_filter(
    Some(member("alice", "team-a")),
    "",
    r#"{"OR":[{"user_id":"alice"},{"team_id":"team-a"}]}"#
)]
#[case::admin_prefix(
    Some(master_caller()),
    "key_prefix=notes/&key=ignored",
    r#"{"key":{"startsWith":"notes/"}}"#
)]
#[case::admin_without_key_filter(Some(master_caller()), "", "null")]
#[tokio::test]
async fn list_joins_key_and_visibility_under_one_and(
    #[case] who: Option<AuthContext>,
    #[case] query: &str,
    #[case] expected: &str,
) {
    let mut fake = FakeTable::seen(Vec::new());
    fake.listed = vec![row("mem-1", "notes/a", Some("alice"), None)];
    let table = Arc::new(fake);
    let uri = format!("/v1/memory?{query}");
    let (status, text) = send(&routes_over(&table), "GET", &uri, "", who).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        text.ends_with(r#""updated_by":null}],"total":1}"#),
        "{text}"
    );
    let calls = table.calls();
    let [Call::Count(counted), Call::Page(paged, page)] = calls.as_slice() else {
        panic!("a count, then a page");
    };
    assert_eq!(serde_json::to_string(counted).unwrap(), expected);
    assert_eq!((paged, *page), (counted, MemoryPage { skip: 0, take: 50 }));
}

#[tokio::test]
async fn list_pages_with_skip_and_take() {
    let table = Arc::new(FakeTable::seen(Vec::new()));
    let (status, text) = send(
        &routes_over(&table),
        "GET",
        "/v1/memory?page=3&page_size=20",
        "",
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(text, r#"{"memories":[],"total":0}"#);
    assert_eq!(
        table.calls(),
        vec![
            Call::Count(None),
            Call::Page(None, MemoryPage { skip: 40, take: 20 })
        ]
    );
}

#[tokio::test]
async fn list_failure_is_the_listing_error() {
    let mut fake = FakeTable::seen(Vec::new());
    fake.reads_fail = true;
    let table = Arc::new(fake);
    let (status, text) = send(
        &routes_over(&table),
        "GET",
        "/v1/memory",
        "",
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text,
        r#"{"detail":"Internal error listing memory entries."}"#
    );
}

#[rstest]
#[case::metadata_object(
    r#"{"key":"note","value":"v","metadata":{"tag":"x"}}"#,
    Some(r#"{"tag":"x"}"#)
)]
#[case::metadata_null(r#"{"key":"note","value":"v","metadata":null}"#, None)]
#[case::metadata_absent(r#"{"key":"note","value":"v"}"#, None)]
#[tokio::test]
async fn create_writes_metadata_only_when_given(
    #[case] body: &str,
    #[case] metadata: Option<&str>,
) {
    let table = Arc::new(FakeTable::seen(Vec::new()));
    let (status, _) = send(
        &routes_over(&table),
        "POST",
        "/v1/memory",
        body,
        Some(member("alice", "team-a")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        table.calls(),
        vec![Call::Create(NewMemory {
            key: "note".to_owned(),
            value: "v".to_owned(),
            metadata: metadata.map(str::to_owned),
            user_id: Some("alice".to_owned()),
            team_id: Some("team-a".to_owned()),
            author: Some("alice".to_owned()),
        })]
    );
}

#[tokio::test]
async fn admin_create_takes_the_requested_scope() {
    let table = Arc::new(FakeTable::seen(Vec::new()));
    let body = r#"{"key":"note","value":"v","user_id":"carol","team_id":"team-b"}"#;
    let (status, text) = send(
        &routes_over(&table),
        "POST",
        "/v1/memory",
        body,
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        text.contains(r#""user_id":"carol","team_id":"team-b""#),
        "{text}"
    );
    let calls = table.calls();
    let [Call::Create(created)] = calls.as_slice() else {
        panic!("the create is the only call");
    };
    assert_eq!(created.author.as_deref(), Some("default_user_id"));
}

#[rstest]
#[case::other_user(
    r#"{"key":"note","value":"v","user_id":"carol"}"#,
    StatusCode::FORBIDDEN,
    r#"{"detail":"Only proxy admins may set user_id to a different user."}"#
)]
#[case::other_team(
    r#"{"key":"note","value":"v","team_id":"team-b"}"#,
    StatusCode::FORBIDDEN,
    r#"{"detail":"Only proxy admins may set team_id to a different team."}"#
)]
#[tokio::test]
async fn member_create_keeps_its_own_scope(
    #[case] body: &str,
    #[case] status: StatusCode,
    #[case] expected: &str,
) {
    let table = Arc::new(FakeTable::seen(Vec::new()));
    let (answered, text) = send(
        &routes_over(&table),
        "POST",
        "/v1/memory",
        body,
        Some(member("alice", "team-a")),
    )
    .await;
    assert_eq!(answered, status);
    assert_eq!(text, expected);
    assert_eq!(table.calls(), Vec::new());
}

#[rstest]
#[case::duplicate(
    Write::Duplicate,
    StatusCode::CONFLICT,
    r#"{"detail":"Memory with key 'note' already exists."}"#
)]
#[case::store_failure(
    Write::Fails,
    StatusCode::INTERNAL_SERVER_ERROR,
    r#"{"detail":"Internal error creating memory entry."}"#
)]
#[tokio::test]
async fn create_failures(
    #[case] answer: Write,
    #[case] status: StatusCode,
    #[case] expected: &str,
) {
    let mut fake = FakeTable::seen(Vec::new());
    fake.create = answer;
    let table = Arc::new(fake);
    let (answered, text) = send(
        &routes_over(&table),
        "POST",
        "/v1/memory",
        NOTE,
        Some(master_caller()),
    )
    .await;
    assert_eq!(answered, status);
    assert_eq!(text, expected);
}

#[rstest]
#[case::owner_deletes(
    Some(member("alice", "team-a")),
    Write::Succeeds,
    StatusCode::OK,
    r#"{"key":"k","deleted":true}"#
)]
#[case::teammate_refused(
    Some(member("bob", "team-a")),
    Write::Succeeds,
    StatusCode::FORBIDDEN,
    r#"{"detail":"You do not have permission to modify this memory entry."}"#
)]
#[case::row_gone(
    Some(member("alice", "team-a")),
    Write::Missing,
    StatusCode::NOT_FOUND,
    r#"{"detail":"Memory with key 'k' not found"}"#
)]
#[case::delete_failure(
    Some(member("alice", "team-a")),
    Write::Fails,
    StatusCode::INTERNAL_SERVER_ERROR,
    r#"{"detail":"Internal error deleting memory entry."}"#
)]
#[tokio::test]
async fn delete_checks_write_access_first(
    #[case] who: Option<AuthContext>,
    #[case] answer: Write,
    #[case] status: StatusCode,
    #[case] expected: &str,
) {
    let mut fake = FakeTable::seen(vec![Some(row("mem-1", "k", Some("alice"), Some("team-a")))]);
    fake.delete = answer;
    let table = Arc::new(fake);
    let (answered, text) = send(&routes_over(&table), "DELETE", "/v1/memory/k", "", who).await;
    assert_eq!(answered, status);
    assert_eq!(text, expected);
    let deleted = table.calls().contains(&Call::Delete("mem-1".to_owned()));
    assert_eq!(deleted, status != StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn delete_of_an_invisible_key_is_a_404() {
    let table = Arc::new(FakeTable::seen(vec![None]));
    let (status, text) = send(
        &routes_over(&table),
        "DELETE",
        "/v1/memory/k",
        "",
        Some(member("bob", "team-a")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(text, r#"{"detail":"Memory with key 'k' not found"}"#);
    assert_eq!(table.calls().len(), 1);
}
