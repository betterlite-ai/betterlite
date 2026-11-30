use futures_util::StreamExt as _;

use crate::errors::HarnessError;
use crate::events::{Event, FileChange};
use crate::session_runtime::error::SessionRuntimeError;
use crate::turn_runtime::TurnEvents as _;
use crate::turn_runtime::control::TurnControl;
use crate::types::{FileChangeKind, StopReason};

use super::support::{
    Item, Plan, ScriptedSandbox, build, done_result, file_change, file_changes, next_item,
    settings, text,
};

#[tokio::test]
async fn files_created_modified_and_deleted_are_yielded_once_in_path_order() {
    let sandbox = ScriptedSandbox::new();
    sandbox.write_file("a_old.txt", "old\n");
    sandbox.write_file("b_gone.txt", "bye\n");
    let plan = Plan::default();
    plan.push(Item::Event(text("start")));
    let mut session = build(&sandbox, &plan, &settings());
    let mut stream =
        Box::pin(session.turn_events("hello".to_owned(), TurnControl::default(), false));
    let first = next_item(&mut stream).await.unwrap();
    assert!(matches!(first, Event::Text { .. }));
    sandbox.write_file("a_old.txt", "new\n");
    sandbox.remove_file("b_gone.txt");
    sandbox.write_file("c_new.txt", "fresh\n");
    let rest = stream.collect::<Vec<_>>().await;
    assert_eq!(sandbox.snapshots(), 2);
    let result = done_result(&rest);
    assert_eq!(result.stop_reason, StopReason::Done);
    let paths = result
        .files
        .iter()
        .map(|change| change.path.as_str())
        .collect::<Vec<_>>();
    assert_eq!(paths, ["a_old.txt", "b_gone.txt", "c_new.txt"]);
    assert_eq!(result.files[0].kind, FileChangeKind::Modified);
    assert_eq!(result.files[1].kind, FileChangeKind::Deleted);
    assert_eq!(result.files[2].kind, FileChangeKind::Created);
    assert!(
        result
            .files
            .iter()
            .all(|change| change.diff.as_deref().is_some_and(|diff| !diff.is_empty()))
    );
    assert!(result.files[0].diff.as_deref().unwrap().contains("+new"));
    assert!(result.files[1].diff.as_deref().unwrap().contains("-bye"));
    assert_eq!(file_changes(&rest), result.files);
    assert_eq!(result.events.len(), 4);
}

#[tokio::test]
async fn files_a_streamed_change_the_snapshot_also_found_is_yielded_once() {
    let sandbox = ScriptedSandbox::new();
    sandbox.write_file("a.txt", "one\n");
    let plan = Plan::default();
    plan.push(Item::Event(text("start")));
    plan.push(Item::Event(file_change("a.txt", FileChangeKind::Modified)));
    let mut session = build(&sandbox, &plan, &settings());
    let mut stream =
        Box::pin(session.turn_events("hello".to_owned(), TurnControl::default(), false));
    let first = next_item(&mut stream).await.unwrap();
    assert!(matches!(first, Event::Text { .. }));
    sandbox.write_file("a.txt", "two\n");
    let rest = stream.collect::<Vec<_>>().await;
    assert_eq!(rest.len(), 2);
    let result = done_result(&rest);
    assert_eq!(result.files.len(), 1);
    assert_eq!(result.files[0].path, "a.txt");
    assert_eq!(result.files[0].kind, FileChangeKind::Modified);
    assert!(result.files[0].diff.is_some());
    assert_eq!(result.events.len(), 2);
    let yielded = rest
        .iter()
        .filter(|item| matches!(item, Ok(Event::FileChange(_))))
        .count();
    assert_eq!(yielded, 1);
}

#[tokio::test]
async fn files_a_streamed_kind_the_snapshot_disagrees_with_is_yielded_as_the_snapshot_saw_it() {
    let sandbox = ScriptedSandbox::new();
    sandbox.write_file("a.txt", "one\n");
    let plan = Plan::default();
    plan.push(Item::Event(text("start")));
    plan.push(Item::Event(file_change("a.txt", FileChangeKind::Deleted)));
    let mut session = build(&sandbox, &plan, &settings());
    let mut stream =
        Box::pin(session.turn_events("hello".to_owned(), TurnControl::default(), false));
    let first = next_item(&mut stream).await.unwrap();
    assert!(matches!(first, Event::Text { .. }));
    sandbox.write_file("a.txt", "two\n");
    let rest = stream.collect::<Vec<_>>().await;
    assert_eq!(rest.len(), 3);
    let result = done_result(&rest);
    assert_eq!(result.files.len(), 1);
    assert_eq!(result.files[0].kind, FileChangeKind::Modified);
    assert!(matches!(
        &rest[1],
        Ok(Event::FileChange(change)) if change.kind == FileChangeKind::Modified
    ));
    assert_eq!(result.events.len(), 3);
}

#[tokio::test]
async fn files_a_snapshot_error_at_the_finish_ends_the_turn_without_done() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Event(text("start")));
    let mut session = build(&sandbox, &plan, &settings());
    let mut stream =
        Box::pin(session.turn_events("hello".to_owned(), TurnControl::default(), false));
    let first = next_item(&mut stream).await.unwrap();
    assert!(matches!(first, Event::Text { .. }));
    sandbox.set_fail_snapshot(true);
    let rest = stream.collect::<Vec<_>>().await;
    assert_eq!(rest.len(), 1);
    assert!(matches!(
        rest.first(),
        Some(Err(SessionRuntimeError::Harness(
            HarnessError::Sandbox { .. }
        )))
    ));
    assert!(session.results.is_empty());
    assert_eq!(sandbox.snapshots(), 2);
}

#[tokio::test]
async fn files_a_streamed_change_the_snapshots_missed_is_kept() {
    let sandbox = ScriptedSandbox::new();
    let plan = Plan::default();
    plan.push(Item::Event(file_change(
        "virtual.txt",
        FileChangeKind::Created,
    )));
    let mut session = build(&sandbox, &plan, &settings());
    let items = super::support::drain(session.turn_events(
        "hello".to_owned(),
        TurnControl::default(),
        false,
    ))
    .await;
    assert_eq!(items.len(), 2);
    let result = done_result(&items);
    assert_eq!(
        result.files,
        vec![FileChange {
            path: "virtual.txt".to_owned(),
            kind: FileChangeKind::Created,
            diff: None,
        }]
    );
    assert_eq!(result.events.len(), 1);
}

#[tokio::test]
async fn files_a_drop_during_the_change_yields_records_no_result() {
    let sandbox = ScriptedSandbox::new();
    sandbox.write_file("a.txt", "one\n");
    let plan = Plan::default();
    plan.push(Item::Event(text("start")));
    let mut session = build(&sandbox, &plan, &settings());
    let mut stream =
        Box::pin(session.turn_events("hello".to_owned(), TurnControl::default(), false));
    let first = next_item(&mut stream).await.unwrap();
    assert!(matches!(first, Event::Text { .. }));
    sandbox.write_file("a.txt", "two\n");
    let change = next_item(&mut stream).await.unwrap();
    assert!(matches!(change, Event::FileChange(_)));
    drop(stream);
    assert!(session.results.is_empty());
}
