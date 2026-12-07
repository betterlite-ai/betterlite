#![cfg(test)]

use std::sync::Mutex;

use crate::access_group_read::types::AccessGroupUpdateRequest;
use crate::access_group_write::fixtures::session::FakeSession;
use crate::access_group_write::fixtures::state::{
    FakeScript, FakeState, seeded_agent, seeded_group, seeded_key, seeded_team,
};
use crate::access_group_write::pipeline as write_pipeline;
use crate::access_group_write::session::MemberRow;

use super::support::fixture;

fn update_request(text: &str) -> AccessGroupUpdateRequest {
    AccessGroupUpdateRequest::from_value(&fixture(text)).expect("the update request parses")
}

fn carries<T>(rows: &[T], row_id: &str, access_group_id: &str) -> bool
where
    T: MemberRow,
{
    rows.iter()
        .find(|row| row.owner() == row_id)
        .and_then(|row| row.groups())
        .unwrap_or_default()
        .contains(&access_group_id.to_owned())
}

#[tokio::test]
async fn repaired_team_delta_vs_stored_key_delta() {
    let mut existing = seeded_group("g1", "math");
    existing.assigned_team_ids = Some(vec!["ghost".to_owned(), "t1".to_owned()]);
    existing.assigned_key_ids = Some(vec!["kghost".to_owned(), "k1".to_owned()]);
    let state = Mutex::new(FakeState {
        groups: vec![existing],
        teams: vec![
            seeded_team("t1", Some("One"), &["g1"]),
            seeded_team("t2", Some("Two"), &["g1"]),
        ],
        keys: vec![seeded_key("k1", &["g1"]), seeded_key("k2", &["g1"])],
        agents: Vec::new(),
    });
    let script = FakeScript::default();
    let session = FakeSession {
        state: &state,
        script: &script,
    };
    let request = update_request(r#"{"assigned_team_ids":["t1"],"assigned_key_ids":["k1"]}"#);
    let outcome = write_pipeline::update(&session, "g1", &request, Some("editor".to_owned()))
        .await
        .expect("the update runs");
    assert!(outcome.teams_to_add.is_empty());
    assert_eq!(outcome.teams_to_remove, vec!["t2".to_owned()]);
    assert!(outcome.keys_to_add.is_empty());
    assert_eq!(outcome.keys_to_remove, vec!["kghost".to_owned()]);
    assert_eq!(outcome.record.updated_by.as_deref(), Some("editor"));

    let guard = state.lock().expect("the fake state");
    assert!(carries(&guard.teams, "t1", "g1"));
    assert!(!carries(&guard.teams, "t2", "g1"));
    assert!(carries(&guard.keys, "k1", "g1"));
    assert!(carries(&guard.keys, "k2", "g1"));
    let stored = guard
        .groups
        .iter()
        .find(|group| group.access_group_id == "g1")
        .cloned()
        .expect("the group row");
    drop(guard);
    assert_eq!(stored.assigned_team_ids, Some(vec!["t1".to_owned()]));
    assert_eq!(stored.assigned_key_ids, Some(vec!["k1".to_owned()]));
}

#[tokio::test]
async fn unchanged_assignment_no_heal() {
    let state = Mutex::new(FakeState {
        groups: vec![seeded_group("g1", "math")],
        teams: vec![seeded_team("t2", Some("Two"), &["g1"])],
        keys: vec![seeded_key("k2", &["g1"])],
        agents: Vec::new(),
    });
    let script = FakeScript::default();
    let session = FakeSession {
        state: &state,
        script: &script,
    };
    let request = update_request(r#"{"description":"note"}"#);
    let outcome = write_pipeline::update(&session, "g1", &request, Some("editor".to_owned()))
        .await
        .expect("the update runs");
    assert!(outcome.teams_to_add.is_empty());
    assert!(outcome.teams_to_remove.is_empty());
    assert!(outcome.keys_to_add.is_empty());
    assert!(outcome.keys_to_remove.is_empty());
    assert_eq!(outcome.record.description.as_deref(), Some("note"));

    let guard = state.lock().expect("the fake state");
    assert!(carries(&guard.teams, "t2", "g1"));
    assert!(carries(&guard.keys, "k2", "g1"));
    let stored = guard
        .groups
        .iter()
        .find(|group| group.access_group_id == "g1")
        .cloned()
        .expect("the group row");
    drop(guard);
    assert_eq!(stored.description.as_deref(), Some("note"));
    assert_eq!(stored.assigned_team_ids, Some(Vec::new()));
    assert_eq!(stored.assigned_key_ids, Some(Vec::new()));
}

#[tokio::test]
async fn null_name_is_rejected_before_the_row_writes() {
    let state = Mutex::new(FakeState {
        groups: vec![seeded_group("g1", "math")],
        teams: Vec::new(),
        keys: Vec::new(),
        agents: Vec::new(),
    });
    let script = FakeScript::default();
    let session = FakeSession {
        state: &state,
        script: &script,
    };
    let request = update_request(r#"{"access_group_name":null,"description":"x"}"#);
    let error = write_pipeline::update(&session, "g1", &request, None)
        .await
        .expect_err("a null name cannot write");
    assert_eq!(error.to_string(), "access_group_name cannot be null");
    let guard = state.lock().expect("the fake state");
    let stored = guard
        .groups
        .iter()
        .find(|group| group.access_group_id == "g1")
        .cloned()
        .expect("the group row");
    drop(guard);
    assert_eq!(stored.access_group_name, "math");
    assert_eq!(stored.description, None);
}

#[tokio::test]
async fn delete_outcome_lists_every_affected_row() {
    let mut existing = seeded_group("g1", "math");
    existing.assigned_team_ids = Some(vec!["ghost".to_owned(), "t1".to_owned()]);
    existing.assigned_key_ids = Some(vec!["kghost".to_owned(), "k1".to_owned()]);
    let state = Mutex::new(FakeState {
        groups: vec![existing],
        teams: vec![
            seeded_team("t1", Some("One"), &["g1"]),
            seeded_team("t2", Some("Two"), &["g1"]),
            seeded_team("t8", Some("Eight"), &[]),
        ],
        keys: vec![seeded_key("k1", &["g1"]), seeded_key("k2", &["g1"])],
        agents: vec![seeded_agent("a1", &["g1"])],
    });
    let script = FakeScript::default();
    let session = FakeSession {
        state: &state,
        script: &script,
    };
    let outcome = write_pipeline::delete(&session, "g1")
        .await
        .expect("the delete runs");
    assert_eq!(outcome.detached_agent_ids, vec!["a1".to_owned()]);
    assert_eq!(
        outcome.affected_team_ids,
        vec!["ghost".to_owned(), "t1".to_owned(), "t2".to_owned()]
    );
    assert_eq!(
        outcome.affected_key_tokens,
        vec!["k1".to_owned(), "k2".to_owned(), "kghost".to_owned()]
    );
    let guard = state.lock().expect("the fake state");
    assert!(guard.groups.is_empty());
    assert!(!carries(&guard.teams, "t1", "g1"));
    assert!(!carries(&guard.teams, "t2", "g1"));
    assert!(!carries(&guard.keys, "k1", "g1"));
    assert!(!carries(&guard.keys, "k2", "g1"));
    drop(guard);
}
