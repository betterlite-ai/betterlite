#![cfg(test)]

use std::sync::Mutex;

use crate::access_group_read::types::AccessGroupUpdateRequest;
use crate::access_group_write::fixtures::session::FakeSession;
use crate::access_group_write::fixtures::state::{
    FakeScript, FakeState, seeded_agent, seeded_group, seeded_key, seeded_team,
};
use crate::access_group_write::pipeline as write_pipeline;

use super::support::fixture;

fn update_request(text: &str) -> AccessGroupUpdateRequest {
    AccessGroupUpdateRequest::from_value(&fixture(text)).expect("the update request parses")
}

fn team_carries(state: &FakeState, team_id: &str, access_group_id: &str) -> bool {
    state
        .teams
        .iter()
        .find(|team| team.team_id == team_id)
        .and_then(|team| team.access_group_ids.as_deref())
        .unwrap_or_default()
        .contains(&access_group_id.to_owned())
}

fn key_carries(state: &FakeState, token: &str, access_group_id: &str) -> bool {
    state
        .keys
        .iter()
        .find(|key| key.token == token)
        .and_then(|key| key.access_group_ids.as_deref())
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

    let state = state.lock().expect("the fake state");
    assert!(team_carries(&state, "t1", "g1"));
    assert!(!team_carries(&state, "t2", "g1"));
    assert!(key_carries(&state, "k1", "g1"));
    assert!(key_carries(&state, "k2", "g1"));
    let stored = state
        .groups
        .iter()
        .find(|group| group.access_group_id == "g1")
        .expect("the group row");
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

    let state = state.lock().expect("the fake state");
    assert!(team_carries(&state, "t2", "g1"));
    assert!(key_carries(&state, "k2", "g1"));
    let stored = state
        .groups
        .iter()
        .find(|group| group.access_group_id == "g1")
        .expect("the group row");
    assert_eq!(stored.description.as_deref(), Some("note"));
    assert_eq!(stored.assigned_team_ids, Some(Vec::new()));
    assert_eq!(stored.assigned_key_ids, Some(Vec::new()));
}

#[tokio::test]
async fn null_name_is_rejected_before_the_row_writes() {
    let state = Mutex::new(FakeState {
        groups: vec![seeded_group("g1", "math")],
        ..FakeState::default()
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
    let state = state.lock().expect("the fake state");
    let stored = state
        .groups
        .iter()
        .find(|group| group.access_group_id == "g1")
        .expect("the group row");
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
    let state = state.lock().expect("the fake state");
    assert!(state.groups.is_empty());
    assert!(!team_carries(&state, "t1", "g1"));
    assert!(!team_carries(&state, "t2", "g1"));
    assert!(!key_carries(&state, "k1", "g1"));
    assert!(!key_carries(&state, "k2", "g1"));
}
