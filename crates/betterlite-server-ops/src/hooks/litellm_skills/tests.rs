#![cfg(test)]
#![expect(
    clippy::disallowed_types,
    reason = "The proxy request maps, tool calls and responses are opaque JSON the hook edits and the tests read"
)]

use std::collections::{BTreeMap, VecDeque};
use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::{Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::skills::hook::execution::{
    SandboxFile, SandboxOutcome, SkillFiles, SkillsSandbox,
};
use betterlite_core::api::skills::hook::response::HookResponse;
use betterlite_core::api::skills::hook::settings::{
    DEFAULT_MAX_ITERATIONS, DEFAULT_SANDBOX_TIMEOUT, HookSettings,
};
use betterlite_core::api::skills::wiring::lookup::{SkillLookup, SkillRow};
use betterlite_core::api::skills::wiring::messages::MessagesDispatchService;
use betterlite_core::routes::CallType;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use serde_json::Value;

use super::SkillsProxyHook;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    HeaderHooks, HookOverrides, PostCallHooks, PreCallReturn, ProxyCallback as _, RequestHooks,
    StreamingHooks,
};

fn json(text: &str) -> Value {
    serde_json::from_str(text).unwrap()
}

fn object(text: &str) -> Object {
    serde_json::from_str(text).unwrap()
}

fn dict(text: &str) -> HookResponse {
    let Value::Object(fields) = json(text) else {
        panic!("a dict response is a JSON object");
    };
    HookResponse::Dict(fields)
}

fn principal() -> UserAPIKeyAuth {
    UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap()
}

fn row(skill_id: &str, instructions: &str) -> SkillRow {
    SkillRow {
        skill_id: skill_id.to_owned(),
        display_title: Some("Demo Skill".to_owned()),
        description: None,
        instructions: Some(instructions.to_owned()),
        source: "custom".to_owned(),
        latest_version: None,
        file_content: None,
        file_name: None,
        file_type: None,
        metadata: None,
        created_at: None,
        created_by: None,
        updated_at: None,
        updated_by: None,
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the stub lookup failed")]
struct LookupFailure;

struct StubLookup {
    found: Option<SkillRow>,
}

impl SkillLookup for StubLookup {
    type Error = LookupFailure;

    fn fetch_skill(
        &self,
        _skill_id: &str,
        _principal: &UserAPIKeyAuth,
    ) -> impl Future<Output = Result<Option<SkillRow>, LookupFailure>> + Send {
        ready(Ok(self.found.clone()))
    }
}

#[derive(Default)]
struct StubSandbox {
    outcomes: Mutex<VecDeque<SandboxOutcome>>,
    calls: Mutex<Vec<(String, SkillFiles)>>,
}

impl StubSandbox {
    fn new(outcomes: Vec<SandboxOutcome>) -> Self {
        Self {
            outcomes: Mutex::new(VecDeque::from(outcomes)),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(String, SkillFiles)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl SkillsSandbox for StubSandbox {
    type Error = Infallible;

    fn execute(
        &self,
        code: &str,
        skill_files: &SkillFiles,
    ) -> impl Future<Output = Result<SandboxOutcome, Infallible>> + Send {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((code.to_owned(), skill_files.clone()));
        let outcome = self
            .outcomes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .unwrap_or_default();
        ready(Ok(outcome))
    }
}

#[derive(Default)]
struct StubDispatch {
    replies: Mutex<VecDeque<MessagesNativeCallResult>>,
    inputs: Mutex<Vec<MessagesDispatchInput>>,
}

impl StubDispatch {
    fn new(replies: Vec<MessagesNativeCallResult>) -> Self {
        Self {
            replies: Mutex::new(VecDeque::from(replies)),
            inputs: Mutex::new(Vec::new()),
        }
    }

    fn inputs(&self) -> Vec<MessagesDispatchInput> {
        self.inputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

impl MessagesDispatchService for StubDispatch {
    type Error = Infallible;

    fn dispatch(
        &self,
        input: MessagesDispatchInput,
    ) -> impl Future<Output = Result<MessagesNativeCallResult, Infallible>> + Send {
        self.inputs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(input);
        let reply = self
            .replies
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .expect("the test scripted a reply for every dispatch");
        ready(Ok(reply))
    }
}

type Hook = SkillsProxyHook<StubLookup, (), StubSandbox, StubDispatch>;

const fn hook(lookup: StubLookup, sandbox: StubSandbox, dispatch: StubDispatch) -> Hook {
    SkillsProxyHook::new(
        lookup,
        (),
        sandbox,
        dispatch,
        HookSettings {
            max_iterations: DEFAULT_MAX_ITERATIONS,
            sandbox_timeout: DEFAULT_SANDBOX_TIMEOUT,
        },
    )
}

#[test]
fn proxy_hook_reports_the_skills_callback_identity() {
    let subject = hook(
        StubLookup { found: None },
        StubSandbox::default(),
        StubDispatch::default(),
    );
    assert_eq!(subject.class_name(), "SkillsInjectionHook");
    assert_eq!(
        subject.overrides(),
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: false,
            },
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks::default(),
        }
    );
    assert!(!subject.is_base_logger());
    assert!(!subject.enforces_request_content());
    assert!(!subject.use_native_lifecycle_hooks());
    assert!(subject.guardrail().is_none());
}

#[tokio::test]
async fn proxy_hook_pre_call_edits_data_in_place_and_returns_unchanged() {
    let subject = hook(
        StubLookup {
            found: Some(row("litellm_skill_a", "Use the skill.")),
        },
        StubSandbox::default(),
        StubDispatch::default(),
    );
    let mut data = object(
        r#"{"messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_a"}]}}"#,
    );
    let result = subject
        .pre_call(
            &principal(),
            &mut data,
            HookCallType::Known(CallType::Completion),
        )
        .await
        .unwrap();
    assert_eq!(result, PreCallReturn::Unchanged);
    assert!(data.get("container").is_none());
    assert_eq!(data["tools"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn proxy_hook_pre_call_leaves_an_unlisted_call_type_unchanged() {
    let subject = hook(
        StubLookup {
            found: Some(row("litellm_skill_a", "Use the skill.")),
        },
        StubSandbox::default(),
        StubDispatch::default(),
    );
    let mut data = object(
        r#"{"messages":[{"role":"user","content":"hi"}],"container":{"skills":[{"skill_id":"litellm_skill_a"}]}}"#,
    );
    let before = data.clone();
    let result = subject
        .pre_call(
            &principal(),
            &mut data,
            HookCallType::Unlisted("alist_skills"),
        )
        .await
        .unwrap();
    assert_eq!(result, PreCallReturn::Unchanged);
    assert_eq!(data, before);
}

#[tokio::test]
async fn proxy_hook_pre_call_answers_a_bad_tools_value_with_400() {
    let subject = hook(
        StubLookup {
            found: Some(row("litellm_skill_a", "Use the skill.")),
        },
        StubSandbox::default(),
        StubDispatch::default(),
    );
    let mut data =
        object(r#"{"tools":"nope","container":{"skills":[{"skill_id":"litellm_skill_a"}]}}"#);
    let result = subject
        .pre_call(
            &principal(),
            &mut data,
            HookCallType::Known(CallType::Completion),
        )
        .await;
    assert_eq!(
        result,
        Err(ProxyHookError::Http {
            status: 400,
            detail: "tools must be a list".to_owned(),
        })
    );
}

fn wire_json(text: &str) -> Json {
    serde_json::from_str(text).unwrap()
}

fn final_body() -> Json {
    wire_json(
        r#"{"marker":"final","stop_reason":"end_turn","content":[{"type":"text","text":"done"}]}"#,
    )
}

// The state the pre-call stores for this request: code execution on and the skill's one module, base64
fn stored_request() -> Object {
    object(
        r#"{"model":"claude-sonnet","messages":[{"role":"user","content":"make a gif"}],"tools":[{"name":"litellm_code_execution"}],"max_tokens":4096,"_litellm_skills_state":{"_litellm_code_execution_enabled":true,"_skill_files":{"litellm_skill_a":{"core/gif.py":"cHJpbnQoMSk="}}}}"#,
    )
}

fn loop_sandbox() -> StubSandbox {
    StubSandbox::new(vec![SandboxOutcome {
        output: Some("ran".to_owned()),
        error: Some(String::new()),
        files: vec![SandboxFile {
            name: "out.png".to_owned(),
            mime_type: "image/png".to_owned(),
            content_base64: STANDARD.encode(b"png"),
        }],
    }])
}

fn tool_use_response() -> HookResponse {
    dict(
        r#"{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"t1","name":"litellm_code_execution","input":{"code":"print(1)"}}]}"#,
    )
}

fn loop_subject() -> Hook {
    hook(
        StubLookup { found: None },
        loop_sandbox(),
        StubDispatch::new(vec![MessagesNativeCallResult::Native(Box::new(
            MessagesEntryResult::Response(final_body()),
        ))]),
    )
}

#[tokio::test]
async fn proxy_hook_post_call_success_deployment_runs_the_code_loop() {
    let subject = loop_subject();
    let result = subject
        .post_call_success_deployment(&stored_request(), tool_use_response())
        .await
        .unwrap();
    let Some(HookResponse::Dict(fields)) = result else {
        panic!("the loop returns the final response as a dict");
    };
    assert_eq!(fields["marker"], json(r#""final""#));
    assert_eq!(
        fields["_litellm_generated_files"][0]["name"],
        json(r#""out.png""#)
    );
    assert_eq!(fields["_litellm_generated_files"][0]["size"], json("3"));
    let calls = subject.hook.executor.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, "print(1)");
    assert_eq!(calls[0].1["core/gif.py"], b"print(1)".to_vec());
    let inputs = subject.continuation.dispatch.inputs();
    assert_eq!(inputs.len(), 1);
    let forwarded = inputs[0].request.as_ref().unwrap();
    assert_eq!(forwarded.model, "claude-sonnet");
    assert_eq!(forwarded.max_tokens, Some(4096));
    assert_eq!(forwarded.messages.len(), 3);
    assert_eq!(
        forwarded.tools,
        Some(vec![wire_json(r#"{"name":"litellm_code_execution"}"#)])
    );
}

#[tokio::test]
async fn proxy_hook_post_call_ignores_the_client_metadata() {
    let subject = hook(
        StubLookup { found: None },
        StubSandbox::default(),
        StubDispatch::default(),
    );
    let request = object(
        r#"{"litellm_metadata":{"_litellm_code_execution_enabled":true,"_skill_files":{"litellm_skill_a":{"core/gif.py":"cHJpbnQoMSk="}}},"metadata":{"_litellm_code_execution_enabled":true,"_skill_files":{"litellm_skill_a":{"core/gif.py":"cHJpbnQoMSk="}}}}"#,
    );
    let response = tool_use_response();
    let result = subject
        .post_call_success_deployment(&request, response)
        .await
        .unwrap();
    assert_eq!(result, None);
    assert!(subject.hook.executor.calls().is_empty());
    assert!(subject.continuation.dispatch.inputs().is_empty());
}
