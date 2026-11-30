#![cfg(test)]

use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use rstest::rstest;

use super::support::{
    Action, CallLog, FakePipelines, FakePrompts, HookParts, RecordingRecorder, auth, callback,
    guardrail, hook, logging, map, messages, params, plain_execution, request, shared, value,
};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::guardrails::pre_call_hook::PreCallHook;
use crate::guardrails::pre_call_hook::walk::ports::PreCallMode;

fn prompt_hook(prompts: &Arc<FakePrompts>) -> PreCallHook {
    let hook = hook(HookParts::new());
    hook.set_prompt_templates(Arc::<FakePrompts>::clone(prompts));
    hook
}

fn assert_prompt_keys_removed(data: &JsonMap) {
    for key in [
        "prompt_id",
        "prompt_environment",
        "prompt_variables",
        "prompt_label",
        "prompt_version",
    ] {
        assert!(!data.contains_key(key));
    }
}

const CHAT_REQUEST: &str = r#"{"model": "gpt-4o", "messages": [{"role": "user", "content": "hi"}], "temperature": 0.5, "custom_flag": true, "prompt_id": "greeting", "prompt_variables": {"name": "Ada"}, "prompt_label": "production", "prompt_version": "2", "prompt_environment": "staging"}"#;

struct ChatPromptScene {
    hook: PreCallHook,
    prompts: Arc<FakePrompts>,
    pipelines: Arc<FakePipelines>,
    log: Arc<CallLog>,
}

fn chat_prompt_scene() -> ChatPromptScene {
    let log = Arc::new(CallLog::default());
    let mut fake = FakePrompts::new(&log);
    fake.messages = messages(
        r#"[{"role": "system", "content": "sys"}, {"role": "user", "content": "Hello Ada"}]"#,
    );
    fake.non_default_params = params(r#"{"temperature": 0.2, "prompt_label": "left"}"#);
    fake.injects = true;
    let prompts = Arc::new(fake);
    let pipelines = Arc::new(FakePipelines::new(&log));
    let parts = HookParts {
        pipelines: Arc::<FakePipelines>::clone(&pipelines),
        ..HookParts::new()
    };
    let hook = hook(parts);
    hook.set_prompt_templates(Arc::<FakePrompts>::clone(&prompts));
    ChatPromptScene {
        hook,
        prompts,
        pipelines,
        log,
    }
}

#[tokio::test]
async fn a_chat_prompt_resolves_the_spec_and_its_callback() {
    let scene = chat_prompt_scene();
    let key = auth();
    let mut state = logging();

    let returned = scene
        .hook
        .run(
            Some(&key),
            Some(map(CHAT_REQUEST)),
            &[],
            request(PreCallMode::Full, CallType::Acompletion, Some(&mut state)),
        )
        .await
        .expect("the prompt applies")
        .expect("the data comes back");

    let resolved = scene.prompts.resolutions();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].prompt_id, "greeting".to_owned());
    assert_eq!(resolved[0].version, Some(2));
    assert_eq!(resolved[0].environment, Some("staging".to_owned()));
    assert_eq!(
        returned.get("model"),
        Some(&JsonValue::String("compiled-model".to_owned()))
    );
    assert_eq!(
        scene.log.entries(),
        vec![
            "resolve:greeting".to_owned(),
            "compile".to_owned(),
            "pipeline".to_owned()
        ]
    );
}

#[tokio::test]
async fn a_chat_prompt_passes_the_request_to_the_compiler() {
    let scene = chat_prompt_scene();
    let key = auth();
    let mut state = logging();

    scene
        .hook
        .run(
            Some(&key),
            Some(map(CHAT_REQUEST)),
            &[],
            request(PreCallMode::Full, CallType::Acompletion, Some(&mut state)),
        )
        .await
        .expect("the prompt applies")
        .expect("the data comes back");
    let compiled = scene.prompts.compiles();
    assert_eq!(compiled.len(), 1);
    assert_eq!(compiled[0].prompt_id, Some("greeting-v2".to_owned()));
    assert_eq!(compiled[0].model, "gpt-4o".to_owned());
    assert_eq!(
        compiled[0].messages,
        messages(r#"[{"role": "user", "content": "hi"}]"#)
    );
    // get_non_default_completion_params drops the chat params only, so model and messages stay
    assert_eq!(
        compiled[0].non_default_params,
        params(
            r#"{"model": "gpt-4o", "messages": [{"role": "user", "content": "hi"}], "custom_flag": true}"#
        )
    );
    assert_eq!(compiled[0].variables, Some(params(r#"{"name": "Ada"}"#)));
    assert_eq!(compiled[0].label, Some("production".to_owned()));
    assert_eq!(compiled[0].version, Some(2));
    assert_eq!(
        compiled[0].request_kwargs,
        params(
            r#"{"model": "gpt-4o", "messages": [{"role": "user", "content": "hi"}], "temperature": 0.5, "custom_flag": true}"#
        )
    );
}

#[tokio::test]
async fn a_chat_prompt_replaces_the_request_fields() {
    let log = Arc::new(CallLog::default());
    let mut fake = FakePrompts::new(&log);
    fake.messages = messages(
        r#"[{"role": "system", "content": "sys"}, {"role": "user", "content": "Hello Ada"}]"#,
    );
    fake.non_default_params = params(r#"{"temperature": 0.2, "prompt_label": "left"}"#);
    fake.injects = true;
    let prompts = Arc::new(fake);
    let hook = prompt_hook(&prompts);
    let key = auth();
    let mut state = logging();

    let returned = hook
        .run(
            Some(&key),
            Some(map(CHAT_REQUEST)),
            &[],
            request(PreCallMode::Full, CallType::Acompletion, Some(&mut state)),
        )
        .await
        .expect("the prompt applies")
        .expect("the data comes back");

    assert_eq!(
        returned.get("messages"),
        Some(&value(
            r#"[{"role": "system", "content": "sys"}, {"role": "user", "content": "Hello Ada"}]"#
        ))
    );
    assert_eq!(returned.get("temperature"), Some(&value("0.2")));
    assert_eq!(
        returned.get("gateway_injected"),
        Some(&JsonValue::Bool(true))
    );
    assert_prompt_keys_removed(&returned);
}

#[tokio::test]
async fn nested_json_values_survive_the_prompt_conversion() {
    let scene = chat_prompt_scene();
    let key = auth();
    let mut state = logging();
    let data = map(
        r#"{"model": "gpt-4o", "messages": [{"role": "user", "content": "hi"}], "prompt_id": "greeting", "prompt_version": 2, "prompt_variables": {"nested": {"list": [1, 2.5, null, true, {"deep": "x"}]}}, "settings": {"flags": [false, null], "count": 3}}"#,
    );

    let returned = scene
        .hook
        .run(
            Some(&key),
            Some(data),
            &[],
            request(PreCallMode::Full, CallType::Acompletion, Some(&mut state)),
        )
        .await
        .expect("the prompt applies")
        .expect("the data comes back");

    let resolved = scene.prompts.resolutions();
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].version, Some(2));
    let compiled = scene.prompts.compiles();
    assert_eq!(compiled.len(), 1);
    assert_eq!(
        compiled[0].variables,
        Some(params(
            r#"{"nested": {"list": [1, 2.5, null, true, {"deep": "x"}]}}"#
        ))
    );
    assert_eq!(
        compiled[0].request_kwargs,
        params(
            r#"{"model": "gpt-4o", "messages": [{"role": "user", "content": "hi"}], "settings": {"flags": [false, null], "count": 3}}"#
        )
    );
    assert_eq!(
        returned.get("settings"),
        Some(&value(r#"{"flags": [false, null], "count": 3}"#))
    );
    assert_prompt_keys_removed(&returned);
}

#[tokio::test]
async fn a_responses_prompt_keeps_the_non_message_input_items() {
    let log = Arc::new(CallLog::default());
    let mut fake = FakePrompts::new(&log);
    fake.messages =
        messages(r#"[{"role": "system", "content": "sys"}, {"role": "user", "content": "hi"}]"#);
    let prompts = Arc::new(fake);
    let hook = prompt_hook(&prompts);
    let key = auth();
    let mut state = logging();
    let data = map(
        r#"{"model": "gpt-4o", "input": [{"role": "user", "content": "hi"}, {"type": "function_call_output", "call_id": "c1", "output": "ok"}], "prompt_id": "greeting"}"#,
    );

    let returned = hook
        .run(
            Some(&key),
            Some(data),
            &[],
            request(PreCallMode::Full, CallType::Aresponses, Some(&mut state)),
        )
        .await
        .expect("the prompt applies")
        .expect("the data comes back");

    let compiled = prompts.compiles();
    assert_eq!(compiled.len(), 1);
    assert_eq!(
        compiled[0].messages,
        messages(r#"[{"role": "user", "content": "hi"}]"#)
    );
    assert_eq!(
        returned.get("input"),
        Some(&value(
            r#"[{"role": "system", "content": "sys"}, {"role": "user", "content": "hi"}, {"type": "function_call_output", "call_id": "c1", "output": "ok"}]"#
        ))
    );
    assert!(!returned.contains_key("messages"));
}

#[tokio::test]
async fn a_prompt_spec_without_a_callback_only_drops_its_keys() {
    let log = Arc::new(CallLog::default());
    let mut fake = FakePrompts::new(&log);
    fake.callback = None;
    let prompts = Arc::new(fake);
    let hook = prompt_hook(&prompts);
    let key = auth();
    let mut state = logging();
    let data = map(
        r#"{"model": "gpt-4o", "messages": [], "prompt_id": "greeting", "prompt_environment": "staging", "prompt_version": "2"}"#,
    );

    let returned = hook
        .run(
            Some(&key),
            Some(data),
            &[],
            request(PreCallMode::Full, CallType::Acompletion, Some(&mut state)),
        )
        .await
        .expect("the walk succeeds")
        .expect("the data comes back");

    assert_eq!(prompts.resolutions().len(), 1);
    assert!(prompts.compiles().is_empty());
    assert!(!returned.contains_key("prompt_id"));
    assert!(!returned.contains_key("prompt_environment"));
    assert_eq!(
        returned.get("prompt_version"),
        Some(&JsonValue::String("2".to_owned()))
    );
}

#[tokio::test]
async fn an_unknown_prompt_leaves_the_request_alone() {
    let log = Arc::new(CallLog::default());
    let mut fake = FakePrompts::new(&log);
    fake.spec = None;
    let prompts = Arc::new(fake);
    let hook = prompt_hook(&prompts);
    let key = auth();
    let mut state = logging();
    let original = map(
        r#"{"model": "gpt-4o", "messages": [], "prompt_id": "missing", "prompt_environment": "staging", "prompt_version": "2"}"#,
    );

    let returned = hook
        .run(
            Some(&key),
            Some(original.clone()),
            &[],
            request(PreCallMode::Full, CallType::Acompletion, Some(&mut state)),
        )
        .await
        .expect("the walk succeeds")
        .expect("the data comes back");

    assert_eq!(prompts.resolutions().len(), 1);
    assert!(prompts.compiles().is_empty());
    assert_eq!(returned, original);
}

#[rstest]
#[case::completion(
    CallType::Completion,
    r#"{"model": "gpt-4o", "messages": [], "prompt_id": "greeting"}"#,
    1
)]
#[case::acompletion(
    CallType::Acompletion,
    r#"{"model": "gpt-4o", "messages": [], "prompt_id": "greeting"}"#,
    1
)]
#[case::aresponses(
    CallType::Aresponses,
    r#"{"model": "gpt-4o", "input": [], "prompt_id": "greeting"}"#,
    1
)]
#[case::text_completion(
    CallType::TextCompletion,
    r#"{"model": "gpt-4o", "prompt": "hi", "prompt_id": "greeting"}"#,
    0
)]
#[case::embedding(
    CallType::Embedding,
    r#"{"model": "gpt-4o", "input": "hi", "prompt_id": "greeting"}"#,
    0
)]
#[tokio::test]
async fn only_chat_and_responses_calls_apply_a_prompt(
    #[case] call_type: CallType,
    #[case] data: &str,
    #[case] compiles: usize,
) {
    let log = Arc::new(CallLog::default());
    let prompts = Arc::new(FakePrompts::new(&log));
    let hook = prompt_hook(&prompts);
    let key = auth();
    let mut state = logging();

    let returned = hook
        .run(
            Some(&key),
            Some(map(data)),
            &[],
            request(PreCallMode::Full, call_type, Some(&mut state)),
        )
        .await
        .expect("the walk succeeds")
        .expect("the data comes back");

    assert_eq!(prompts.compiles().len(), compiles);
    if compiles == 0 {
        assert_eq!(
            returned.get("prompt_id"),
            Some(&JsonValue::String("greeting".to_owned()))
        );
    } else {
        assert!(!returned.contains_key("prompt_id"));
    }
}

#[tokio::test]
async fn guardrails_only_mode_never_applies_a_prompt() {
    let log = Arc::new(CallLog::default());
    let prompts = Arc::new(FakePrompts::new(&log));
    let hook = prompt_hook(&prompts);
    let key = auth();
    let mut state = logging();
    let data = map(r#"{"model": "gpt-4o", "messages": [], "prompt_id": "greeting"}"#);

    let returned = hook
        .run(
            Some(&key),
            Some(data),
            &[],
            request(
                PreCallMode::GuardrailsOnly,
                CallType::Acompletion,
                Some(&mut state),
            ),
        )
        .await
        .expect("the walk succeeds")
        .expect("the data comes back");

    assert!(prompts.resolutions().is_empty());
    assert_eq!(
        returned.get("prompt_id"),
        Some(&JsonValue::String("greeting".to_owned()))
    );
}

#[tokio::test]
async fn without_a_logging_object_no_prompt_is_applied() {
    let log = Arc::new(CallLog::default());
    let prompts = Arc::new(FakePrompts::new(&log));
    let hook = prompt_hook(&prompts);
    let key = auth();
    let data = map(r#"{"model": "gpt-4o", "messages": [], "prompt_id": "greeting"}"#);

    let returned = hook
        .run(
            Some(&key),
            Some(data),
            &[],
            request(PreCallMode::Full, CallType::Acompletion, None),
        )
        .await
        .expect("the walk succeeds")
        .expect("the data comes back");

    assert!(prompts.resolutions().is_empty());
    assert_eq!(
        returned.get("prompt_id"),
        Some(&JsonValue::String("greeting".to_owned()))
    );
}

#[tokio::test]
async fn a_null_prompt_id_is_not_a_prompt() {
    let log = Arc::new(CallLog::default());
    let prompts = Arc::new(FakePrompts::new(&log));
    let hook = prompt_hook(&prompts);
    let key = auth();
    let mut state = logging();
    let data = map(r#"{"model": "gpt-4o", "messages": [], "prompt_id": null}"#);

    let returned = hook
        .run(
            Some(&key),
            Some(data),
            &[],
            request(PreCallMode::Full, CallType::Acompletion, Some(&mut state)),
        )
        .await
        .expect("the walk succeeds")
        .expect("the data comes back");

    assert!(prompts.resolutions().is_empty());
    assert_eq!(returned.get("prompt_id"), Some(&JsonValue::Null));
}

#[tokio::test]
async fn a_null_prompt_label_is_no_label() {
    let log = Arc::new(CallLog::default());
    let prompts = Arc::new(FakePrompts::new(&log));
    let hook = prompt_hook(&prompts);
    let key = auth();
    let mut state = logging();
    let data = map(
        r#"{"model": "gpt-4o", "messages": [], "prompt_id": "greeting", "prompt_label": null}"#,
    );

    hook.run(
        Some(&key),
        Some(data),
        &[],
        request(PreCallMode::Full, CallType::Acompletion, Some(&mut state)),
    )
    .await
    .expect("the prompt applies")
    .expect("the data comes back");

    let compiled = prompts.compiles();
    assert_eq!(compiled.len(), 1);
    assert_eq!(compiled[0].label, None);
}

#[tokio::test]
async fn a_prompt_error_stops_the_walk() {
    let log = Arc::new(CallLog::default());
    let mut fake = FakePrompts::new(&log);
    fake.error = Some("prompt backend down");
    let prompts = Arc::new(fake);
    let hook = prompt_hook(&prompts);
    let key = auth();
    let mut state = logging();
    let data = map(r#"{"model": "gpt-4o", "messages": [], "prompt_id": "greeting"}"#);

    let outcome = hook
        .run(
            Some(&key),
            Some(data),
            &[],
            request(PreCallMode::Full, CallType::Acompletion, Some(&mut state)),
        )
        .await;

    assert_eq!(
        outcome,
        Err(ProxyHookError::Other("prompt backend down".to_owned()))
    );
    assert_eq!(prompts.compiles().len(), 1);
}

#[tokio::test]
async fn a_prompt_error_still_records_the_metadata() {
    let log = Arc::new(CallLog::default());
    let mut fake = FakePrompts::new(&log);
    fake.error = Some("prompt backend down");
    let prompts = Arc::new(fake);
    let mut execution = plain_execution();
    execution.recorder = Arc::new(RecordingRecorder {
        log: Arc::clone(&log),
    });
    let parts = HookParts {
        execution: Arc::new(execution),
        ..HookParts::new()
    };
    let hook = hook(parts);
    hook.set_prompt_templates(Arc::<FakePrompts>::clone(&prompts));
    let key = auth();
    let mut state = logging();
    let data = map(
        r#"{"model": "gpt-4o", "messages": [], "prompt_id": "greeting", "metadata": {"guardrails": ["pii"]}}"#,
    );

    let outcome = hook
        .run(
            Some(&key),
            Some(data),
            &[],
            request(PreCallMode::Full, CallType::Acompletion, Some(&mut state)),
        )
        .await;

    assert_eq!(
        outcome,
        Err(ProxyHookError::Other("prompt backend down".to_owned()))
    );
    assert_eq!(log.entries().last(), Some(&"record:pii".to_owned()));
}

#[rstest]
#[case::prompt_id(r#"{"model": "gpt-4o", "prompt_id": 7}"#, "prompt_id must be a string")]
#[case::messages(
    r#"{"model": "gpt-4o", "messages": "hi", "prompt_id": "greeting"}"#,
    "messages must be a list"
)]
#[case::prompt_variables(
    r#"{"model": "gpt-4o", "messages": [], "prompt_id": "greeting", "prompt_variables": []}"#,
    "prompt_variables must be an object"
)]
#[case::prompt_label(
    r#"{"model": "gpt-4o", "messages": [], "prompt_id": "greeting", "prompt_label": 5}"#,
    "prompt_label must be a string"
)]
#[tokio::test]
async fn a_malformed_prompt_field_is_a_400(#[case] data: &str, #[case] detail: &str) {
    let log = Arc::new(CallLog::default());
    let prompts = Arc::new(FakePrompts::new(&log));
    let hook = prompt_hook(&prompts);
    let key = auth();
    let mut state = logging();

    let outcome = hook
        .run(
            Some(&key),
            Some(map(data)),
            &[],
            request(PreCallMode::Full, CallType::Acompletion, Some(&mut state)),
        )
        .await;

    assert_eq!(
        outcome,
        Err(ProxyHookError::Http {
            status: 400,
            detail: detail.to_owned(),
        })
    );
    assert!(prompts.compiles().is_empty());
}

#[tokio::test]
async fn a_responses_input_that_is_not_text_or_a_list_is_a_400() {
    let log = Arc::new(CallLog::default());
    let prompts = Arc::new(FakePrompts::new(&log));
    let hook = prompt_hook(&prompts);
    let key = auth();
    let mut state = logging();
    let data = map(r#"{"model": "gpt-4o", "input": 7, "prompt_id": "greeting"}"#);

    let outcome = hook
        .run(
            Some(&key),
            Some(data),
            &[],
            request(PreCallMode::Full, CallType::Aresponses, Some(&mut state)),
        )
        .await;

    assert_eq!(
        outcome,
        Err(ProxyHookError::Http {
            status: 400,
            detail: "input must be a string or a list of input items".to_owned(),
        })
    );
}

#[tokio::test]
async fn the_raw_snapshot_sees_the_compiled_prompt() {
    let scene = chat_prompt_scene();
    let mut scanning = guardrail("pii");
    scanning.scans_raw = true;
    let (_, scanner_callback) =
        shared(callback("Scanner", Action::Pass, &scene.log).guarding(scanning));
    let key = auth();
    let mut state = logging();

    let returned = scene
        .hook
        .run(
            Some(&key),
            Some(map(CHAT_REQUEST)),
            &[scanner_callback],
            request(PreCallMode::Full, CallType::Acompletion, Some(&mut state)),
        )
        .await
        .expect("the walk succeeds")
        .expect("the data comes back");

    let seen = scene.pipelines.seen();
    let raw = seen[0].raw.as_ref().expect("the snapshot exists");
    assert_eq!(raw.get("messages"), returned.get("messages"));
    assert_eq!(
        raw.get("model"),
        Some(&JsonValue::String("compiled-model".to_owned()))
    );
    assert!(!raw.contains_key("prompt_id"));
}
