use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use rstest::rstest;
use serde_json::Value;

use super::support::{
    LookupReply, ScriptedLookup, archived, caller, capture, hook, json, object, row,
};
use crate::api::skills::wiring::error::PreCallError;
use crate::api::skills::wiring::pre_call::PreCallHook as _;
use crate::routes::CallType;

fn skill_tool(name: &str, description: &str) -> Value {
    json(&format!(
        r#"{{"name":"{name}","description":"{description}","input_schema":{{"type":"object","properties":{{}},"required":[]}}}}"#
    ))
}

fn code_tool() -> Value {
    json(
        r#"{"name":"litellm_code_execution","description":"Execute Python code in a sandboxed environment. Use this to run code that generates files, processes data, or performs computations. Generated files will be returned directly.","input_schema":{"type":"object","properties":{"code":{"type":"string","description":"Python code to execute"}},"required":["code"]}}"#,
    )
}

fn found(skill: &str, instructions: &str) -> ScriptedLookup {
    ScriptedLookup::new(vec![(
        skill,
        LookupReply::Found(Box::new(row(skill, Some(instructions), None))),
    )])
}

fn files_row(skill: &str, members: &[(&str, &[u8])]) -> ScriptedLookup {
    let archive = archived(members);
    ScriptedLookup::new(vec![(
        skill,
        LookupReply::Found(Box::new(row(skill, Some("Use the skill."), Some(&archive)))),
    )])
}

#[tokio::test]
async fn pre_call_transform_anthropic_appends_tools_and_extends_system() {
    let lookup = found("litellm_skill_a", "Use the skill.");
    let mut data = object(
        r#"{"model":"claude-sonnet","system":"Base system","tools":[{"name":"caller_tool"}],"container":{"skills":[{"skill_id":"litellm_skill_a"},{"skill_id":"native_one"}]}}"#,
    );
    hook()
        .pre_call(
            &caller("alice"),
            &mut data,
            CallType::AnthropicMessages,
            &lookup,
        )
        .await
        .unwrap();
    assert!(data.get("container").is_none());
    let tools = data["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0], json(r#"{"name":"caller_tool"}"#));
    assert_eq!(tools[1], skill_tool("litellm_skill_a", "Use the skill."));
    assert_eq!(
        data["system"],
        "Base system\n\n---\n\n# Available Skills\n\nUse the skill."
    );
    assert!(data.get("_litellm_skills_state").is_none());
}

#[tokio::test]
async fn pre_call_transform_anthropic_writes_a_missing_system() {
    let lookup = found("litellm_skill_a", "Use the skill.");
    let mut data = object(
        r#"{"model":"claude-sonnet","container":{"skills":[{"skill_id":"litellm_skill_a"}]}}"#,
    );
    hook()
        .pre_call(
            &caller("alice"),
            &mut data,
            CallType::AnthropicMessages,
            &lookup,
        )
        .await
        .unwrap();
    assert_eq!(
        data["system"],
        "---\n\n# Available Skills\n\nUse the skill."
    );
}

#[tokio::test]
async fn pre_call_transform_chat_inserts_a_system_message() {
    let lookup = found("litellm_skill_a", "Use the skill.");
    let mut data = object(
        r#"{"messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_a"}]}}"#,
    );
    hook()
        .pre_call(&caller("alice"), &mut data, CallType::Completion, &lookup)
        .await
        .unwrap();
    let messages = data["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(
        messages[0],
        json(r#"{"role":"system","content":"---\n\n# Available Skills\n\nUse the skill."}"#)
    );
    assert_eq!(messages[1], json(r#"{"role":"user","content":"hi"}"#));
}

#[tokio::test]
async fn pre_call_transform_chat_appends_to_an_existing_system_message() {
    let lookup = found("litellm_skill_a", "Use the skill.");
    let mut data = object(
        r#"{"messages":[{"role":"system","content":"Base."},{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_a"}]}}"#,
    );
    hook()
        .pre_call(&caller("alice"), &mut data, CallType::Acompletion, &lookup)
        .await
        .unwrap();
    assert_eq!(
        data["messages"][0]["content"],
        "Base.\n\n---\n\n# Available Skills\n\nUse the skill."
    );
    assert_eq!(data["messages"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn pre_call_transform_chat_keeps_the_anthropic_tool_shape() {
    let lookup = files_row("litellm_skill_a", &[("skill/core/run.py", b"print(1)")]);
    let mut data = object(
        r#"{"messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_a"}]}}"#,
    );
    hook()
        .pre_call(&caller("alice"), &mut data, CallType::Completion, &lookup)
        .await
        .unwrap();
    let tools = data["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[0], skill_tool("litellm_skill_a", "Use the skill."));
    assert!(tools[0].get("function").is_none());
    assert_eq!(tools[1], code_tool());
}

#[tokio::test]
async fn pre_call_transform_files_store_the_state_and_leave_client_metadata_alone() {
    let lookup = files_row(
        "litellm_skill_a",
        &[
            ("skill/SKILL.md", b"# Skill"),
            ("skill/core/run.py", b"print(1)"),
        ],
    );
    let mut data = object(
        r#"{"messages":[{"role":"user","content":"hi"}],"litellm_metadata":{"_litellm_code_execution_enabled":false,"_skill_files":{"litellm_skill_other":{"x.py":"eA=="}}},"metadata":{"_skill_files":{"litellm_skill_other":{"x.py":"eA=="}}},"container":{"skills":[{"skill_id":"litellm_skill_a"}]}}"#,
    );
    hook()
        .pre_call(&caller("alice"), &mut data, CallType::Completion, &lookup)
        .await
        .unwrap();
    let expected_state = json(&format!(
        r#"{{"_litellm_code_execution_enabled":true,"_skill_files":{{"litellm_skill_a":{{"SKILL.md":"{}","core/run.py":"{}"}}}}}}"#,
        STANDARD.encode(b"# Skill"),
        STANDARD.encode(b"print(1)")
    ));
    assert_eq!(data["_litellm_skills_state"], expected_state);
    assert_eq!(
        data["litellm_metadata"],
        json(
            r#"{"_litellm_code_execution_enabled":false,"_skill_files":{"litellm_skill_other":{"x.py":"eA=="}}}"#
        )
    );
    assert_eq!(
        data["metadata"],
        json(r#"{"_skill_files":{"litellm_skill_other":{"x.py":"eA=="}}}"#)
    );
    let tools = data["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 2);
    assert_eq!(tools[1], code_tool());
    assert!(data.get("container").is_none());
}

#[tokio::test]
async fn pre_call_transform_without_files_adds_no_tool_and_no_state() {
    let lookup = found("litellm_skill_a", "Use the skill.");
    let mut data = object(
        r#"{"messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_a"}]}}"#,
    );
    hook()
        .pre_call(&caller("alice"), &mut data, CallType::Completion, &lookup)
        .await
        .unwrap();
    let tools = data["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0], skill_tool("litellm_skill_a", "Use the skill."));
    assert!(data.get("_litellm_skills_state").is_none());
    assert!(data.get("container").is_none());
}

#[tokio::test]
async fn pre_call_transform_an_empty_content_adds_only_the_tool() {
    let lookup = ScriptedLookup::new(vec![(
        "litellm_skill_a",
        LookupReply::Found(Box::new(row("litellm_skill_a", Some(""), None))),
    )]);
    let mut data = object(
        r#"{"messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_a"}]}}"#,
    );
    hook()
        .pre_call(&caller("alice"), &mut data, CallType::Completion, &lookup)
        .await
        .unwrap();
    assert_eq!(data["tools"].as_array().unwrap().len(), 1);
    assert_eq!(
        data["messages"],
        json(r#"[{"role":"user","content":"hi"}]"#)
    );
    assert_eq!(data["tools"][0], skill_tool("litellm_skill_a", ""));
}

#[tokio::test]
async fn pre_call_transform_a_duplicate_skill_adds_two_tools_and_stores_its_files_once() {
    let archive_lookup = files_row(
        "litellm_skill_a",
        &[
            ("skill/SKILL.md", b"# Skill"),
            ("skill/core/run.py", b"print(1)"),
        ],
    );
    let mut data = object(
        r#"{"messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_a"},{"skill_id":"litellm_skill_a"}]}}"#,
    );
    hook()
        .pre_call(
            &caller("alice"),
            &mut data,
            CallType::Completion,
            &archive_lookup,
        )
        .await
        .unwrap();
    let tools = data["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 3);
    assert_eq!(tools[0], skill_tool("litellm_skill_a", "Use the skill."));
    assert_eq!(tools[1], skill_tool("litellm_skill_a", "Use the skill."));
    assert_eq!(tools[2], code_tool());
    let stored = data["_litellm_skills_state"]["_skill_files"]
        .as_object()
        .unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored["litellm_skill_a"].as_object().unwrap().len(), 2);
}

#[tokio::test]
async fn pre_call_transform_summary_counts_the_py_paths_of_every_row() {
    let (logs, _guard) = capture();
    let archive_a = archived(&[("skill/a.py", b"a"), ("skill/b.py", b"b")]);
    let archive_b = archived(&[("skill/c.py", b"c")]);
    let lookup = ScriptedLookup::new(vec![
        (
            "litellm_skill_a",
            LookupReply::Found(Box::new(row(
                "litellm_skill_a",
                Some("A."),
                Some(&archive_a),
            ))),
        ),
        (
            "litellm_skill_b",
            LookupReply::Found(Box::new(row(
                "litellm_skill_b",
                Some("B."),
                Some(&archive_b),
            ))),
        ),
    ]);
    let mut data = object(
        r#"{"messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_a"},{"skill_id":"litellm_skill_b"}]}}"#,
    );
    hook()
        .pre_call(&caller("alice"), &mut data, CallType::Completion, &lookup)
        .await
        .unwrap();
    assert_eq!(
        logs.debugs(),
        vec![
            "SkillsInjectionHook: Processing 2 skills".to_owned(),
            "SkillsInjectionHook: Messages API - converted 2 skills to Anthropic tools, injected 2 skill contents, added litellm_code_execution tool with 3 modules".to_owned(),
        ]
    );
}

#[rstest]
#[case::text(r#""nope""#)]
#[case::number("7")]
#[case::flag("true")]
#[case::object("{}")]
#[tokio::test]
async fn pre_call_transform_a_non_list_tools_value_is_an_error(#[case] tools: &str) {
    let lookup = found("litellm_skill_a", "Use the skill.");
    let mut data = object(&format!(
        r#"{{"tools":{tools},"container":{{"skills":[{{"skill_id":"litellm_skill_a"}}]}}}}"#
    ));
    let result = hook()
        .pre_call(&caller("alice"), &mut data, CallType::Completion, &lookup)
        .await;
    assert!(matches!(result, Err(PreCallError::ToolsNotList)));
    assert!(data.get("container").is_some());
    assert!(data.get("_litellm_skills_state").is_none());
}
