use rstest::rstest;

use super::support::{
    LookupReply, ScriptedLookup, anonymous, caller, capture, hook, json, object, row,
};
use crate::api::skills::wiring::pre_call::PreCallHook as _;
use crate::routes::CallType;

const MISSING_WARNING: &str =
    "SkillsInjectionHook: Skill 'litellm_skill_a' not found in LiteLLM DB";
const PROCESSING_THREE: &str = "SkillsInjectionHook: Processing 3 skills";

#[rstest]
#[case::embedding(CallType::Embedding)]
#[case::aembedding(CallType::Aembedding)]
#[case::text_completion(CallType::TextCompletion)]
#[case::aanthropic_messages(CallType::AanthropicMessages)]
#[case::responses(CallType::Aresponses)]
#[tokio::test]
async fn pre_call_gate_other_call_types_leave_data_untouched(#[case] call_type: CallType) {
    let (logs, _guard) = capture();
    let lookup = ScriptedLookup::new(vec![(
        "litellm_skill_a",
        LookupReply::Found(Box::new(row(
            "litellm_skill_a",
            Some("Use the skill."),
            None,
        ))),
    )]);
    let before = object(
        r#"{"model":"gpt-4o","container":{"skills":[{"skill_id":"litellm_skill_a"}]},"messages":[{"role":"user","content":"hi"}]}"#,
    );
    let mut data = before.clone();
    hook()
        .pre_call(&caller("alice"), &mut data, call_type, &lookup)
        .await
        .unwrap();
    assert_eq!(data, before);
    assert!(lookup.ids().is_empty());
    assert!(logs.entries().is_empty());
}

#[rstest]
#[case::absent(r#"{"model":"gpt-4o"}"#)]
#[case::null(r#"{"container":null}"#)]
#[case::empty_object(r#"{"container":{}}"#)]
#[case::without_skills(r#"{"container":{"type":"code_execution"}}"#)]
#[case::string(r#"{"container":"cntr_123"}"#)]
#[case::list(r#"{"container":[]}"#)]
#[case::skills_null(r#"{"container":{"skills":null}}"#)]
#[case::skills_empty(r#"{"container":{"skills":[]}}"#)]
#[case::skills_object(r#"{"container":{"skills":{"skill_id":"litellm_skill_a"}}}"#)]
#[case::skills_text(r#"{"container":{"skills":"litellm_skill_a"}}"#)]
#[tokio::test]
async fn pre_call_gate_container_shapes_leave_data_untouched(#[case] text: &str) {
    let (logs, _guard) = capture();
    let lookup = ScriptedLookup::new(Vec::new());
    let before = object(text);
    let mut data = before.clone();
    hook()
        .pre_call(&anonymous(), &mut data, CallType::Completion, &lookup)
        .await
        .unwrap();
    assert_eq!(data, before);
    assert!(lookup.ids().is_empty());
    assert!(logs.entries().is_empty());
}

#[tokio::test]
async fn pre_call_gate_counts_raw_entries_and_fetches_only_the_litellm_ids() {
    let (logs, _guard) = capture();
    let lookup = ScriptedLookup::new(vec![("litellm_skill_a", LookupReply::Missing)]);
    let before = object(
        r#"{"container":{"skills":[7,"native",{"skill_id":"native_one"},{"skill_id":"litellm_skill_a"},{"skill_id":null},{"skill_id":42},{}]}}"#,
    );
    let mut data = before.clone();
    hook()
        .pre_call(&caller("alice"), &mut data, CallType::Completion, &lookup)
        .await
        .unwrap();
    assert_eq!(data, before);
    assert_eq!(lookup.ids(), vec!["litellm_skill_a"]);
    assert_eq!(
        logs.debugs(),
        vec!["SkillsInjectionHook: Processing 7 skills"]
    );
    assert_eq!(logs.warnings(), vec![MISSING_WARNING]);
}

#[tokio::test]
async fn pre_call_gate_fetches_in_order_with_the_callers_principal() {
    let (logs, _guard) = capture();
    let lookup = ScriptedLookup::new(vec![
        (
            "litellm_skill_b",
            LookupReply::Found(Box::new(row("litellm_skill_b", Some("Use B."), None))),
        ),
        (
            "litellm_skill_a",
            LookupReply::Found(Box::new(row("litellm_skill_a", Some("Use A."), None))),
        ),
    ]);
    let mut data = object(
        r#"{"container":{"skills":[{"skill_id":"litellm_skill_b"},{"skill_id":"native_one"},{"skill_id":"litellm_skill_a"}]},"messages":[{"role":"user","content":"hi"}]}"#,
    );
    hook()
        .pre_call(&caller("alice"), &mut data, CallType::Completion, &lookup)
        .await
        .unwrap();
    assert_eq!(lookup.ids(), vec!["litellm_skill_b", "litellm_skill_a"]);
    assert_eq!(lookup.subjects(), vec!["alice", "alice"]);
    assert_eq!(data["tools"][0]["name"], "litellm_skill_b");
    assert_eq!(data["tools"][1]["name"], "litellm_skill_a");
    assert_eq!(
        logs.debugs().first().map(String::as_str),
        Some(PROCESSING_THREE)
    );
}

#[tokio::test]
async fn pre_call_gate_missing_and_failed_fetches_warn_and_keep_the_container() {
    let (logs, _guard) = capture();
    let lookup = ScriptedLookup::new(vec![
        ("litellm_skill_a", LookupReply::Missing),
        ("litellm_skill_b", LookupReply::Failed("database offline")),
    ]);
    let before = object(
        r#"{"container":{"skills":[{"skill_id":"litellm_skill_a"},{"skill_id":"litellm_skill_b"}]}}"#,
    );
    let mut data = before.clone();
    hook()
        .pre_call(&anonymous(), &mut data, CallType::Completion, &lookup)
        .await
        .unwrap();
    assert_eq!(data, before);
    assert_eq!(
        logs.warnings(),
        vec![
            MISSING_WARNING.to_owned(),
            "SkillsInjectionHook: Error fetching skill litellm_skill_b: database offline"
                .to_owned(),
            "SkillsInjectionHook: Skill 'litellm_skill_b' not found in LiteLLM DB".to_owned(),
        ]
    );
}

#[tokio::test]
async fn pre_call_gate_a_kept_row_removes_the_container_despite_a_failed_fetch() {
    let (logs, _guard) = capture();
    let lookup = ScriptedLookup::new(vec![
        (
            "litellm_skill_a",
            LookupReply::Found(Box::new(row("litellm_skill_a", Some("Use A."), None))),
        ),
        ("litellm_skill_b", LookupReply::Failed("timeout")),
    ]);
    let mut data = object(
        r#"{"container":{"skills":[{"skill_id":"litellm_skill_a"},{"skill_id":"litellm_skill_b"}]},"messages":[{"role":"user","content":"hi"}]}"#,
    );
    hook()
        .pre_call(&caller("alice"), &mut data, CallType::Completion, &lookup)
        .await
        .unwrap();
    assert!(data.get("container").is_none());
    let tools = data["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["name"], "litellm_skill_a");
    assert_eq!(
        logs.warnings(),
        vec![
            "SkillsInjectionHook: Error fetching skill litellm_skill_b: timeout".to_owned(),
            "SkillsInjectionHook: Skill 'litellm_skill_b' not found in LiteLLM DB".to_owned(),
        ]
    );
}

#[tokio::test]
async fn pre_call_gate_clears_a_forged_state_and_leaves_client_metadata_alone() {
    let mut data = object(
        r#"{"_litellm_skills_state":{"_litellm_code_execution_enabled":true,"_skill_files":{"litellm_skill_a":{"core/run.py":"cHJpbnQoMSk="}}},"litellm_metadata":{"_litellm_code_execution_enabled":true,"_skill_files":{"litellm_skill_a":{"core/run.py":"cHJpbnQoMSk="}}},"metadata":{"_skill_files":{"litellm_skill_a":{"core/run.py":"cHJpbnQoMSk="}}}}"#,
    );
    let lookup = ScriptedLookup::new(Vec::new());
    hook()
        .pre_call(&anonymous(), &mut data, CallType::Completion, &lookup)
        .await
        .unwrap();
    assert!(data.get("_litellm_skills_state").is_none());
    assert_eq!(
        data["litellm_metadata"],
        json(
            r#"{"_litellm_code_execution_enabled":true,"_skill_files":{"litellm_skill_a":{"core/run.py":"cHJpbnQoMSk="}}}"#
        )
    );
    assert_eq!(
        data["metadata"],
        json(r#"{"_skill_files":{"litellm_skill_a":{"core/run.py":"cHJpbnQoMSk="}}}"#)
    );
    assert!(lookup.ids().is_empty());
}
