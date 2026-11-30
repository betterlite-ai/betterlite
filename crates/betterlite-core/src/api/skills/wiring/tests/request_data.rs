use indexmap::IndexMap;
use rstest::rstest;

use super::support::{files, json, object};
use crate::api::skills::continuation::request::RequestMetadata;
use crate::api::skills::wiring::request::{
    SKILLS_STATE_KEY, skills_request_data, store_skills_state, stored_skills_state,
};

fn stored_files() -> RequestMetadata {
    RequestMetadata {
        code_execution_enabled: true,
        skill_files: IndexMap::from([(
            "litellm_skill_a".to_owned(),
            files(&[("core/run.py", "print(1)")]),
        )]),
    }
}

#[test]
fn request_data_reads_model_messages_tools_and_max_tokens() {
    let request = object(
        r#"{"model":"claude-sonnet","messages":[{"role":"user","content":"hi"}],"tools":[{"name":"litellm_code_execution"}],"max_tokens":4096}"#,
    );
    let data = skills_request_data(&request, stored_files());
    assert_eq!(data.model, "claude-sonnet");
    assert_eq!(
        data.messages,
        vec![json(r#"{"role":"user","content":"hi"}"#)]
    );
    assert_eq!(
        data.tools,
        vec![json(r#"{"name":"litellm_code_execution"}"#)]
    );
    assert_eq!(data.max_tokens, Some(4096));
    assert!(data.skills.code_execution_enabled);
    assert_eq!(
        data.skills.skill_files["litellm_skill_a"]["core/run.py"],
        b"print(1)".to_vec()
    );
}

#[rstest]
#[case::empty("{}")]
#[case::wrong_types(r#"{"model":7,"messages":{"role":"user"},"tools":"none","max_tokens":"4096"}"#)]
#[case::nulls(r#"{"model":null,"messages":null,"tools":null,"max_tokens":null}"#)]
#[case::fractional(r#"{"max_tokens":3.5}"#)]
#[test]
fn request_data_defaults_absent_and_wrongly_typed_fields(#[case] text: &str) {
    let data = skills_request_data(&object(text), RequestMetadata::default());
    assert_eq!(data.model, "");
    assert!(data.messages.is_empty());
    assert!(data.tools.is_empty());
    assert_eq!(data.max_tokens, None);
    assert!(!data.skills.code_execution_enabled);
    assert!(data.skills.skill_files.is_empty());
}

#[test]
fn request_data_ignores_client_metadata_with_the_private_keys() {
    let request = object(
        r#"{"litellm_metadata":{"_litellm_code_execution_enabled":true,"_skill_files":{"litellm_skill_a":{"core/run.py":"cHJpbnQoMSk="}}},"metadata":{"_litellm_code_execution_enabled":true,"_skill_files":{"litellm_skill_a":{"core/run.py":"cHJpbnQoMSk="}}}}"#,
    );
    let data = skills_request_data(&request, stored_skills_state(&request));
    assert!(!data.skills.code_execution_enabled);
    assert!(data.skills.skill_files.is_empty());
}

#[test]
fn request_data_round_trips_the_stored_state() {
    let mut request = object(r#"{"model":"gpt-4o"}"#);
    store_skills_state(&mut request, &stored_files());
    assert_eq!(
        request[SKILLS_STATE_KEY],
        json(
            r#"{"_litellm_code_execution_enabled":true,"_skill_files":{"litellm_skill_a":{"core/run.py":"cHJpbnQoMSk="}}}"#
        )
    );
    let state = stored_skills_state(&request);
    assert!(state.code_execution_enabled);
    assert_eq!(
        state.skill_files["litellm_skill_a"]["core/run.py"],
        b"print(1)".to_vec()
    );
}

#[test]
fn request_data_skips_undecodable_state_entries() {
    let request = object(
        r#"{"_litellm_skills_state":{"_litellm_code_execution_enabled":"yes","_skill_files":{"litellm_skill_a":{"good":"cHJpbnQoMSk=","bad":"not base64","number":7},"litellm_skill_b":3}}}"#,
    );
    let state = stored_skills_state(&request);
    assert!(!state.code_execution_enabled);
    assert_eq!(state.skill_files.len(), 1);
    assert_eq!(
        state.skill_files["litellm_skill_a"]["good"],
        b"print(1)".to_vec()
    );
    assert_eq!(state.skill_files["litellm_skill_a"].len(), 1);
}

#[rstest]
#[case::number(r#"{"_litellm_skills_state":7}"#)]
#[case::list(r#"{"_litellm_skills_state":[]}"#)]
#[case::text(r#"{"_litellm_skills_state":"enabled"}"#)]
#[test]
fn request_data_reads_a_non_object_state_as_the_default(#[case] text: &str) {
    let state = stored_skills_state(&object(text));
    assert!(!state.code_execution_enabled);
    assert!(state.skill_files.is_empty());
}

#[test]
fn request_data_reads_files_without_the_flag() {
    let request = object(
        r#"{"_litellm_skills_state":{"_skill_files":{"litellm_skill_a":{"core/run.py":"cHJpbnQoMSk="}}}}"#,
    );
    let state = stored_skills_state(&request);
    assert!(!state.code_execution_enabled);
    assert_eq!(state.skill_files.len(), 1);
}

#[test]
fn request_data_storing_no_files_clears_any_earlier_state() {
    let mut request = object(
        r#"{"_litellm_skills_state":{"_litellm_code_execution_enabled":true,"_skill_files":{"litellm_skill_a":{"core/run.py":"cHJpbnQoMSk="}}}}"#,
    );
    store_skills_state(&mut request, &RequestMetadata::default());
    assert!(request.get(SKILLS_STATE_KEY).is_none());
}
