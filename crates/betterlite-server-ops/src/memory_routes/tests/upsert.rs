use std::sync::Arc;

use axum::http::StatusCode;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::auth_context::testing::master_caller;
use rstest::rstest;

use super::fakes::{Call, FakeTable, Write, member, routes_over, row, send};
use crate::memory_records::models::MemoryRow;
use crate::memory_routes::table::{MemoryChanges, NewMemory};

fn alice_note() -> MemoryRow {
    row("mem-1", "k", Some("alice"), Some("team-a"))
}

fn changes(value: Option<&str>, metadata: Option<&str>, updated_by: &str) -> MemoryChanges {
    MemoryChanges {
        value: value.map(str::to_owned),
        metadata: metadata.map(str::to_owned),
        updated_by: Some(updated_by.to_owned()),
    }
}

#[tokio::test]
async fn put_without_value_or_metadata_is_a_400() {
    let table = Arc::new(FakeTable::seen(vec![Some(alice_note())]));
    let body = r#"{"value":null,"user_id":"alice"}"#;
    let (status, text) = send(
        &routes_over(&table),
        "PUT",
        "/v1/memory/k",
        body,
        Some(member("alice", "team-a")),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        text,
        r#"{"detail":"Request body must include at least one of: value, metadata."}"#
    );
    assert_eq!(table.calls(), Vec::new());
}

#[rstest]
#[case::value_keeps_metadata(r#"{"value":"new"}"#, changes(Some("new"), None, "alice"))]
#[case::explicit_null_clears_metadata(
    r#"{"value":"new","metadata":null}"#,
    changes(Some("new"), Some("null"), "alice")
)]
#[case::metadata_only(
    r#"{"metadata":{"tag":"x"}}"#,
    changes(None, Some(r#"{"tag":"x"}"#), "alice")
)]
#[tokio::test]
async fn put_updates_only_the_fields_sent(#[case] body: &str, #[case] expected: MemoryChanges) {
    let table = Arc::new(FakeTable::seen(vec![Some(alice_note())]));
    let (status, _) = send(
        &routes_over(&table),
        "PUT",
        "/v1/memory/k",
        body,
        Some(member("alice", "team-a")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let calls = table.calls();
    assert!(matches!(calls.first(), Some(Call::Lookup(_))));
    assert_eq!(
        calls.get(1..),
        Some([Call::Update("mem-1".to_owned(), expected)].as_slice())
    );
}

#[tokio::test]
async fn put_on_a_teammates_row_is_a_403() {
    let table = Arc::new(FakeTable::seen(vec![Some(alice_note())]));
    let (status, text) = send(
        &routes_over(&table),
        "PUT",
        "/v1/memory/k",
        r#"{"value":"x"}"#,
        Some(member("bob", "team-a")),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(
        text,
        r#"{"detail":"You do not have permission to modify this memory entry."}"#
    );
    assert_eq!(table.calls().len(), 1);
}

#[tokio::test]
async fn put_create_needs_a_value() {
    let table = Arc::new(FakeTable::seen(vec![None]));
    let (status, text) = send(
        &routes_over(&table),
        "PUT",
        "/v1/memory/k",
        r#"{"metadata":{"tag":"x"}}"#,
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        text,
        r#"{"detail":"Cannot create a new memory via PUT without a 'value'."}"#
    );
    assert_eq!(table.calls().len(), 1);
}

#[rstest]
#[case::null_metadata_is_omitted(r#"{"value":"v","metadata":null}"#, None)]
#[case::metadata_is_written(r#"{"value":"v","metadata":{"tag":"x"}}"#, Some(r#"{"tag":"x"}"#))]
#[tokio::test]
async fn put_creates_with_the_path_key(#[case] body: &str, #[case] metadata: Option<&str>) {
    let table = Arc::new(FakeTable::seen(vec![None]));
    let (status, text) = send(
        &routes_over(&table),
        "PUT",
        "/v1/memory/team/notes",
        body,
        Some(member("alice", "team-a")),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(text.contains(r#""key":"team/notes","value":"v""#), "{text}");
    assert_eq!(
        table.calls().get(1),
        Some(&Call::Create(NewMemory {
            key: "team/notes".to_owned(),
            value: "v".to_owned(),
            metadata: metadata.map(str::to_owned),
            user_id: Some("alice".to_owned()),
            team_id: Some("team-a".to_owned()),
            author: Some("alice".to_owned()),
        }))
    );
}

#[tokio::test]
async fn put_create_honors_the_admin_scope() {
    let table = Arc::new(FakeTable::seen(vec![None]));
    let body = r#"{"value":"v","user_id":"carol","team_id":null}"#;
    let (status, _) = send(
        &routes_over(&table),
        "PUT",
        "/v1/memory/k",
        body,
        Some(master_caller()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let calls = table.calls();
    let [Call::Lookup(_), Call::Create(created)] = calls.as_slice() else {
        panic!("the create runs after the lookup");
    };
    assert_eq!(created.user_id.as_deref(), Some("carol"));
    assert_eq!(created.team_id, None);
}

#[rstest]
#[case::owner_updates_after_the_race(
    Some(member("alice", "team-a")),
    Some(alice_note()),
    StatusCode::OK,
    4
)]
#[case::teammate_refused_after_the_race(
    Some(member("bob", "team-a")),
    Some(alice_note()),
    StatusCode::FORBIDDEN,
    3
)]
#[case::invisible_winner_is_a_409(Some(member("alice", "team-a")), None, StatusCode::CONFLICT, 3)]
#[tokio::test]
async fn put_race_reads_the_row_again(
    #[case] who: Option<AuthContext>,
    #[case] winner: Option<MemoryRow>,
    #[case] status: StatusCode,
    #[case] call_count: usize,
) {
    let mut fake = FakeTable::seen(vec![None, winner]);
    fake.create = Write::Duplicate;
    let table = Arc::new(fake);
    let (answered, text) = send(
        &routes_over(&table),
        "PUT",
        "/v1/memory/k",
        r#"{"value":"x"}"#,
        who,
    )
    .await;
    assert_eq!(answered, status, "{text}");
    let calls = table.calls();
    assert_eq!(calls.len(), call_count);
    assert!(matches!(
        calls.as_slice(),
        [Call::Lookup(_), Call::Create(_), Call::Lookup(_), ..]
    ));
}

#[tokio::test]
async fn invisible_race_winner_answers_the_duplicate_text() {
    let mut fake = FakeTable::seen(vec![None, None]);
    fake.create = Write::Duplicate;
    let table = Arc::new(fake);
    let (_, text) = send(
        &routes_over(&table),
        "PUT",
        "/v1/memory/k",
        r#"{"value":"x"}"#,
        Some(master_caller()),
    )
    .await;
    assert_eq!(text, r#"{"detail":"Memory with key 'k' already exists."}"#);
}

#[rstest]
#[case::create_failure(vec![None], Write::Fails, Write::Succeeds, false)]
#[case::update_failure(vec![Some(alice_note())], Write::Succeeds, Write::Fails, false)]
#[case::lookup_failure(vec![Some(alice_note())], Write::Succeeds, Write::Succeeds, true)]
#[tokio::test]
async fn store_failures_become_the_upsert_error(
    #[case] lookups: Vec<Option<MemoryRow>>,
    #[case] create: Write,
    #[case] update: Write,
    #[case] reads_fail: bool,
) {
    let mut fake = FakeTable::seen(lookups);
    fake.create = create;
    fake.update = update;
    fake.reads_fail = reads_fail;
    let table = Arc::new(fake);
    let (status, text) = send(
        &routes_over(&table),
        "PUT",
        "/v1/memory/k",
        r#"{"value":"x"}"#,
        Some(member("alice", "team-a")),
    )
    .await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        text,
        r#"{"detail":"Internal error updating memory entry."}"#
    );
}

#[tokio::test]
async fn update_that_finds_no_row_is_a_404() {
    let mut fake = FakeTable::seen(vec![Some(alice_note())]);
    fake.update = Write::Missing;
    let table = Arc::new(fake);
    let (status, text) = send(
        &routes_over(&table),
        "PUT",
        "/v1/memory/k",
        r#"{"value":"x"}"#,
        Some(member("alice", "team-a")),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(text, r#"{"detail":"Memory with key 'k' not found"}"#);
}
