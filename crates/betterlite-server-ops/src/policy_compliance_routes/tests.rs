#![cfg(test)]

use super::agent::{AgentChat, AgentResponse, chat_body_from_inputs, rejection_message};
use super::apply::{ApplyOutcome, ComplianceGuardrails, GuardrailErrorEntry, apply_live};
use super::error::ComplianceFailure;
use super::request::decode_test_request;
use super::routes::{ComplianceState, routes};
use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_auth::auth_identity::records::Principal;
use betterlite_config::sections::guardrail_identity::item::GuardrailValue;
use betterlite_db::tool_policy_store::registry::ToolPolicyRegistry;
use betterlite_db::tool_records::records::ToolInputPolicy;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_guardrails::custom_code::RESPONSE_REJECTION_GUARDRAIL_CODE;
use betterlite_guardrails::custom_code::runtime::{
    CallArguments, CallOutput, LoadFailure, LoadedModule, ModuleHost, RuntimeFailure,
};
use betterlite_guardrails::custom_code_execution::execution::error::SandboxError;
use betterlite_guardrails::custom_code_execution::sandbox::CompiledProgram;
use betterlite_guardrails::custom_code_execution::sandbox::globals::SandboxGlobals;
use betterlite_guardrails::generic_guardrail_contracts::GuardrailInputType;
use betterlite_guardrails::guardrail_base::failure::GuardrailFailure;
use betterlite_guardrails::guardrail_base::inputs::GuardrailApiInputs;
use betterlite_guardrails::guardrail_base::settings::GuardrailSettings;
use betterlite_guardrails::guardrail_message_scope::Object;
use betterlite_guardrails::tool_policy::ToolPolicyGuardrail;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::{ChatRequest, MessageContent, Role};
use betterlite_policy::registry::PolicyRegistry;
use betterlite_server_base::auth_context::testing::master_caller;
use betterlite_server_guardrails::failure_hook::ports::Clock;
use betterlite_server_guardrails::guardrail_dispatch::live::LiveGuardrail;
use betterlite_server_guardrails::guardrail_ports::tool_policy::{
    AuthToolNames, StoreToolPolicies,
};
use chrono::{DateTime, FixedOffset, Utc};
use indexmap::IndexMap;
use rstest::rstest;
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::mem;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;
use tracing::{Level, subscriber::set_default};
use tracing_subscriber::fmt;

fn assert_wire<T>(value: &T, expected: &str)
where
    T: Serialize,
{
    let bytes = serde_json::to_vec(value).unwrap();
    assert_body(&bytes, expected);
}

fn assert_body(body: &[u8], expected: &str) {
    let actual = serde_json::from_slice::<Json>(body).unwrap();
    assert_eq!(actual, serde_json::from_str::<Json>(expected).unwrap());
}

#[rstest]
fn replays_the_compliance_request_corpus(
    #[files("fuzz/corpus/compliance_request/*")] path: PathBuf,
) {
    drop(decode_test_request(&fs::read(path).unwrap()));
}

#[rstest]
#[case::absent("{}")]
#[case::legacy(r#"{"inputs":{"texts":["unused"]}}"#)]
#[case::nulls(r#"{"policy_names":null,"guardrail_names":null,"inputs_list":null,"request_data":null,"input_type":null,"agent_id":null}"#)]
fn decode_defaults(#[case] source: &str) {
    let request = decode_test_request(source.as_bytes()).unwrap();
    assert!(request.inputs_list.is_empty());
    assert!(request.policy_names.is_empty());
    assert!(request.guardrail_names.is_empty());
    assert!(request.request_data.is_empty());
    assert_eq!(request.input_type, GuardrailInputType::Request);
    assert_eq!(request.agent_id, None);
}

#[test]
fn decode_keeps_declared_inputs_and_drops_extras() {
    let request = decode_test_request(
        br#"{
        "inputs_list":[{"texts":["x"],"images":[],"model":"m","tools":[{"type":"function"}],
            "structured_messages":[{"role":"system","content":"start"}],
            "tool_calls":[{"id":"a"}],"stream_holdback_chars":[0],"unknown":1}],
        "policy_names":["p"],"guardrail_names":["g"],"agent_id":"",
        "input_type":"response","request_data":{"nested":[0.25,null]},"unknown":true
    }"#,
    )
    .unwrap();
    assert_eq!(request.policy_names, ["p"]);
    assert_eq!(request.guardrail_names, ["g"]);
    assert_eq!(request.agent_id.as_deref(), Some(""));
    assert_eq!(request.input_type, GuardrailInputType::Response);
    assert_wire(&request.request_data, r#"{"nested":[0.25,null]}"#);
    assert_wire(
        &request.inputs_list,
        r#"[{
            "texts":["x"],"images":[],"model":"m","tools":[{"type":"function"}],
            "structured_messages":[{"role":"system","content":"start"}],
            "tool_calls":[{"id":"a"}],"stream_holdback_chars":[0]
        }]"#,
    );
}

#[rstest]
#[case::empty(b"")]
#[case::malformed(b"{")]
#[case::binary(&[255_u8])]
#[case::trailing(b"{}{}")]
#[case::null(b"null")]
#[case::array(b"  []")]
#[case::names(br#"{"policy_names":"one"}"#)]
#[case::guardrails(br#"{"guardrail_names":[3]}"#)]
#[case::data(br#"{"request_data":[]}"#)]
#[case::inputs(br#"{"inputs_list":{}}"#)]
#[case::item(br#"{"inputs_list":[[]]}"#)]
#[case::texts(br#"{"inputs_list":[{"texts":[2]}]}"#)]
#[case::agent(br#"{"agent_id":2}"#)]
#[case::kind(br#"{"input_type":"Response"}"#)]
fn decode_rejects_bad_shapes(#[case] bytes: &[u8]) {
    decode_test_request(bytes).unwrap_err();
}

#[rstest]
#[case::role(r#"{"role":"alien","content":"hello"}"#)]
#[case::user(r#"{"role":"user"}"#)]
#[case::system(r#"{"role":"system","content":null}"#)]
#[case::developer(r#"{"role":"developer"}"#)]
#[case::tool(r#"{"role":"tool","content":"done"}"#)]
#[case::name(r#"{"role":"function","content":null,"tool_call_id":null}"#)]
#[case::function_id(r#"{"role":"function","name":"read","content":"x"}"#)]
#[case::function_content(r#"{"role":"function","name":"read","tool_call_id":null}"#)]
#[case::part(r#"{"role":"user","content":[{"type":"bad"}]}"#)]
#[case::text(r#"{"role":"user","content":[{"type":"text","text":false}]}"#)]
#[case::image(r#"{"role":"user","content":[{"type":"image_url","image_url":{}}]}"#)]
#[case::wrong_role(r#"{"role":"assistant","content":[{"type":"file","file":{}}]}"#)]
#[case::tool_part(r#"{"role":"tool","tool_call_id":"t","content":[{"type":"thinking"}]}"#)]
#[case::thinking_list(r#"{"role":"assistant","thinking_blocks":"bad"}"#)]
#[case::thinking_kind(r#"{"role":"assistant","thinking_blocks":[{"type":"text","text":"x"}]}"#)]
#[case::thinking_cache(
    r#"{"role":"assistant","thinking_blocks":[{"type":"thinking","cache_control":3}]}"#
)]
#[case::redacted(
    r#"{"role":"assistant","thinking_blocks":[{"type":"redacted_thinking","data":false}]}"#
)]
#[case::reasoning_list(r#"{"role":"assistant","reasoning_items":{}}"#)]
#[case::reasoning_kind(r#"{"role":"assistant","reasoning_items":[{"type":"message"}]}"#)]
#[case::reasoning_data(
    r#"{"role":"assistant","reasoning_items":[{"type":"reasoning","encrypted_content":true}]}"#
)]
#[case::summary(
    r#"{"role":"assistant","reasoning_items":[{"type":"reasoning","summary":[{"type":"text"}]}]}"#
)]
#[case::summary_text(r#"{"role":"assistant","reasoning_items":[{"type":"reasoning","summary":[{"type":"summary_text","text":null}]}]}"#)]
#[case::assistant_cache(r#"{"role":"assistant","cache_control":{"type":"ephemeral","ttl":"30m"}}"#)]
#[case::user_cache(r#"{"role":"user","content":"x","cache_control":null}"#)]
#[case::system_cache(r#"{"role":"system","content":"x","cache_control":{"type":"explicit"}}"#)]
#[case::developer_cache(r#"{"role":"developer","content":"x","cache_control":{}}"#)]
#[case::text_cache(r#"{"role":"user","content":[{"type":"text","text":"x","cache_control":{"type":"ephemeral","ttl":null}}]}"#)]
#[case::tool_text_cache(r#"{"role":"tool","tool_call_id":"id","content":[{"type":"text","text":"x","cache_control":false}]}"#)]
#[case::thinking_part(
    r#"{"role":"assistant","content":[{"type":"thinking","cache_control":"bad"}]}"#
)]
#[case::image_format(
    r#"{"role":"user","content":[{"type":"image_url","image_url":{"url":"x","format":3}}]}"#
)]
#[case::video_metadata(
    r#"{"role":"user","content":[{"type":"file","file":{"video_metadata":[]}}]}"#
)]
#[case::null_video_metadata(
    r#"{"role":"user","content":[{"type":"file","file":{"video_metadata":null}}]}"#
)]
#[case::provider_fields(r#"{"role":"assistant","tool_calls":[{"id":"a","type":"function","function":{"provider_specific_fields":"bad"}}]}"#)]
#[case::function_fields(
    r#"{"role":"assistant","function_call":{"provider_specific_fields":false}}"#
)]
#[tokio::test]
async fn route_rejects_invalid_messages_before_dispatch(
    #[case] message: &str,
    #[values("", r#""agent_id":"chat","#)] agent: &str,
) {
    let fixture = Fixture::default();
    let body = format!(
        r#"{{{agent}"guardrail_names":["append"],"inputs_list":[{{}},{{"structured_messages":[{{"role":"assistant"}},{message}]}}]}}"#
    );
    decode_test_request(body.as_bytes()).unwrap_err();
    let (status, response) = send(routes(fixture.state()), &body).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let error = serde_json::from_slice::<Object>(&response).unwrap();
    assert!(error.contains_key("detail"));
    assert!(fixture.guards.seen.lock().unwrap().is_empty());
    assert!(fixture.chat.requests.lock().unwrap().is_empty());
    assert_eq!(fixture.ticks.load(Ordering::SeqCst), 0);
}

#[test]
fn decode_preserves_optional_message_fields() {
    let rows = r#"[
        {"role":"system","content":"x","cache_control":{"type":"ephemeral"}},
        {"role":"developer","content":"x","cache_control":{"type":"ephemeral","ttl":"1h"}},
        {"role":"user","cache_control":{"type":"ephemeral","ttl":"5m"},"content":[
            {"type":"text","text":"x","cache_control":{"type":"ephemeral"}},
            {"type":"image_url","image_url":{"url":"x","format":"png"}},
            {"type":"file","file":{"video_metadata":{"fps":24}}}
        ]},
        {"role":"assistant","cache_control":{"type":"ephemeral"},"content":[
            {"type":"thinking","cache_control":{"provider":true}},
            {"type":"redacted_thinking","data":"x","cache_control":null}
        ],"thinking_blocks":[{"type":"thinking","signature":null},{"type":"redacted_thinking"}],
        "reasoning_items":[{"type":"reasoning","id":"r","encrypted_content":null,
            "summary":[{"type":"summary_text","text":"x"}]}],
        "tool_calls":[{"type":"function","id":"a","function":{"provider_specific_fields":{"key":1}}}]},
        {"role":"assistant","thinking_blocks":null,"reasoning_items":null,
            "function_call":{"provider_specific_fields":null}}
    ]"#;
    let body = format!(r#"{{"inputs_list":[{{"structured_messages":{rows}}}]}}"#);
    let request = decode_test_request(body.as_bytes()).unwrap();
    assert_wire(&request.inputs_list[0].structured_messages, rows);
}

#[test]
fn decode_rejects_incomplete_assistant_tool_call() {
    let request = br#"{"inputs_list":[{"structured_messages":[
        {"role":"assistant","tool_calls":[{"id":"a","function":{"name":"read"}}]}
    ]}]}"#;
    decode_test_request(request).unwrap_err();
}

#[test]
fn decode_accepts_all_six_message_roles() {
    let request = decode_test_request(br#"{"inputs_list":[{"structured_messages":[
        {"role":"system","content":"system"},
        {"role":"developer","content":[]},
        {"role":"user","content":[{"type":"text","text":"read"},{"type":"image_url","image_url":{"url":"x"}},{"type":"file","file":{"file_id":"f"}}]},
        {"role":"assistant","content":[{"type":"thinking","thinking":"read"}]},
        {"role":"assistant","content":null,"tool_calls":[{"id":"id","type":"function","function":{"name":"read","arguments":"{}"}}]},
        {"role":"assistant"},
        {"role":"tool","tool_call_id":"id","content":[{"type":"tool_reference","tool_name":"read"}]},
        {"role":"function","name":"read","tool_call_id":null,"content":null}
    ]}]}"#).unwrap();
    let rows = request.inputs_list[0].structured_messages.as_ref().unwrap();
    assert_eq!(rows.len(), 8);
    assert_eq!(rows[7].extra.get("content"), Some(&GuardrailValue::Null));
}

#[derive(Default)]
struct Guards {
    seen: Mutex<Vec<(String, GuardrailInputType, Object)>>,
}

#[async_trait]
impl ComplianceGuardrails for Guards {
    async fn apply(
        &self,
        name: &str,
        inputs: &GuardrailApiInputs,
        data: &mut Object,
        kind: GuardrailInputType,
    ) -> ApplyOutcome {
        self.seen
            .lock()
            .unwrap()
            .push((name.to_owned(), kind, data.clone()));
        data.insert("last".to_owned(), GuardrailValue::Text(name.to_owned()));
        match name {
            "missing" => ApplyOutcome::NotFound,
            "inherited" => ApplyOutcome::NoApplyGuardrail,
            "block" | "deny" => ApplyOutcome::Done(Err(GuardrailFailure::Http {
                status: 400,
                detail: format!("{name} failed"),
            })),
            _ => {
                let mut changed = inputs.clone();
                changed.texts.get_or_insert_default().push(name.to_owned());
                ApplyOutcome::Done(Ok(changed))
            }
        }
    }
}

fn policies() -> PolicyRegistry {
    let mut registry = PolicyRegistry::default();
    let raw = serde_json::from_str(r#"{
        "parent":{"guardrails":["z","removed"]},
        "child":{"inherit":"parent","guardrails":{"add":["a","d"],"remove":["removed"]},"condition":{"model":"other"}},
        "second":{"guardrails":["c"]}
    }"#).unwrap();
    registry.load_policies(raw).unwrap();
    registry
}

#[tokio::test]
async fn apply_unions_inheritance_without_context_and_orders_once() {
    let fixture = Fixture::default();
    let state = fixture.state();
    *state.policies.lock().unwrap() = policies();
    let request = decode_test_request(
        br#"{
        "policy_names":["child","unknown","second"],
        "guardrail_names":["d","b","b"],"request_data":{"model":"m"},"input_type":"response"
    }"#,
    )
    .unwrap();
    let result = state
        .apply_policies(&request, GuardrailApiInputs::default())
        .await;
    assert_eq!(result.inputs.texts.unwrap(), ["a", "b", "c", "d", "z"]);
    assert!(result.guardrail_errors.is_empty());
    let seen = mem::take(&mut *fixture.guards.seen.lock().unwrap());
    assert_eq!(seen.len(), 5);
    assert!(
        seen.iter()
            .all(|(_, kind, _)| *kind == GuardrailInputType::Response)
    );
    assert_eq!(seen[0].2, request.request_data);
    assert_eq!(
        seen[1].2.get("last"),
        Some(&GuardrailValue::Text("a".to_owned()))
    );
    assert!(!request.request_data.contains_key("last"));
}

#[rstest]
#[case::none("{}")]
#[case::uninitialized(r#"{"policy_names":["child"]}"#)]
#[tokio::test]
async fn apply_empty_set_keeps_inputs(#[case] body: &str) {
    let fixture = Fixture::default();
    let state = fixture.state();
    let mut registry = policies();
    registry.initialized = false;
    *state.policies.lock().unwrap() = registry;
    let inputs = serde_json::from_str::<GuardrailApiInputs>(r#"{"texts":["original"]}"#).unwrap();
    let request = decode_test_request(body.as_bytes()).unwrap();
    let result = state.apply_policies(&request, inputs.clone()).await;
    assert_eq!(result.inputs, inputs);
    assert!(result.guardrail_errors.is_empty());
    assert!(fixture.guards.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn apply_skips_and_keeps_running_after_each_failure() {
    let fixture = Fixture::default();
    let request = decode_test_request(
        br#"{"policy_names":["child"],
        "guardrail_names":["z","missing","deny","inherited","block","a"]}"#,
    )
    .unwrap();
    let result = fixture
        .state()
        .apply_policies(&request, GuardrailApiInputs::default())
        .await;
    assert_eq!(result.inputs.texts.unwrap(), ["a", "z"]);
    assert_eq!(
        result.guardrail_errors,
        [
            GuardrailErrorEntry {
                guardrail_name: "block".to_owned(),
                message: "block failed".to_owned()
            },
            GuardrailErrorEntry {
                guardrail_name: "deny".to_owned(),
                message: "deny failed".to_owned()
            },
        ]
    );
    let seen = mem::take(&mut *fixture.guards.seen.lock().unwrap());
    assert_eq!(
        seen.iter()
            .map(|(name, _, _)| name.as_str())
            .collect::<Vec<_>>(),
        ["a", "block", "deny", "inherited", "missing", "z"]
    );
    assert!(
        seen.iter()
            .all(|(_, kind, _)| *kind == GuardrailInputType::Request)
    );
}

#[tokio::test]
async fn apply_live_skips_a_class_without_an_override() {
    let result = apply_live(
        &LiveGuardrail::Compression,
        &GuardrailApiInputs::default(),
        &mut Object::new(),
        GuardrailInputType::Request,
    )
    .await;
    assert!(matches!(result, ApplyOutcome::NoApplyGuardrail));
}

const PATH: &str = "/utils/test_policies_and_guardrails";

#[derive(Default)]
struct Chat {
    answers: Mutex<VecDeque<Result<AgentResponse, ComplianceFailure>>>,
    requests: Mutex<Vec<(ChatRequest, String)>>,
}

#[async_trait]
impl AgentChat for Chat {
    async fn complete(
        &self,
        request: ChatRequest,
        principal: &Principal,
    ) -> Result<AgentResponse, ComplianceFailure> {
        self.requests
            .lock()
            .unwrap()
            .push((request, principal.subject.clone()));
        self.answers.lock().unwrap().pop_front().unwrap()
    }
}

#[derive(Default, Clone)]
struct Sandbox {
    loads: Arc<AtomicUsize>,
    calls: Arc<Mutex<Vec<CallArguments>>>,
    results: Arc<Mutex<VecDeque<GuardrailValue>>>,
}

impl ModuleHost for Sandbox {
    fn load(
        &self,
        program: &CompiledProgram,
        _globals: &SandboxGlobals,
    ) -> Result<Box<dyn LoadedModule>, SandboxError<LoadFailure>> {
        if program.original != RESPONSE_REJECTION_GUARDRAIL_CODE {
            return Err(SandboxError::Failed(LoadFailure::MissingFunction));
        }
        self.loads.fetch_add(1, Ordering::SeqCst);
        Ok(Box::new(self.clone()))
    }
}

impl LoadedModule for Sandbox {
    fn call(&self, arguments: CallArguments) -> Result<CallOutput, SandboxError<RuntimeFailure>> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(arguments);
        self.results
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop_front()
            .map(CallOutput::Value)
            .ok_or_else(|| {
                SandboxError::Failed(RuntimeFailure {
                    message: "unexpected sandbox call".to_owned(),
                })
            })
    }
}

struct Ticks(Arc<AtomicUsize>);

impl Clock for Ticks {
    fn now(&self) -> DateTime<FixedOffset> {
        self.0.fetch_add(1, Ordering::SeqCst);
        DateTime::<Utc>::UNIX_EPOCH.fixed_offset()
    }
}

#[derive(Default)]
struct Fixture {
    guards: Arc<Guards>,
    chat: Arc<Chat>,
    host: Sandbox,
    ticks: Arc<AtomicUsize>,
}

fn proxy_error(status: u16, message: String) -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message,
        error_type: "internal_server_error".to_owned(),
        param: None,
        code: ExceptionCode::Status(i64::from(status)),
        headers: BTreeMap::new(),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

impl Fixture {
    fn state(&self) -> ComplianceState {
        let guards = Arc::clone(&self.guards);
        let chat = Arc::clone(&self.chat);
        ComplianceState {
            policies: Arc::new(Mutex::new(PolicyRegistry::default())),
            guardrails: guards,
            chat,
            host: Arc::new(self.host.clone()),
            code_clock: || Duration::ZERO,
            tracker: TaskTracker::new(),
            clock: Arc::new(Ticks(Arc::clone(&self.ticks))),
            handle_exception_on_proxy: Arc::new(|failure, location| {
                assert!(location.file().ends_with("routes.rs"));
                match failure {
                    ComplianceFailure::Http { status, detail } => proxy_error(status, detail),
                    ComplianceFailure::Proxy(error) => *error,
                    other @ (ComplianceFailure::Messages(_)
                    | ComplianceFailure::Guardrail(_)
                    | ComplianceFailure::Compiler(_)
                    | ComplianceFailure::Auth(_)) => proxy_error(500, other.to_string()),
                }
            }),
        }
    }

    fn answer(&self, response: &str) {
        let answer = serde_json::from_str(response).unwrap();
        self.chat.answers.lock().unwrap().push_back(Ok(answer));
    }

    fn sandbox_reply(&self, source: &str) {
        let reply = serde_json::from_str(source).unwrap();
        self.host.results.lock().unwrap().push_back(reply);
    }
}

async fn send(app: Router, body: &str) -> (StatusCode, Vec<u8>) {
    let request = Request::post(PATH)
        .extension(master_caller())
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    (status, bytes.to_vec())
}

#[rstest]
#[case::hello("{}", "Hello")]
#[case::empty(r#"{"texts":[]}"#, "Hello")]
#[case::empty_text(r#"{"texts":[""]}"#, "")]
#[case::single(r#"{"texts":["question"]}"#, "question")]
#[case::many(
    r#"{"structured_messages":[],"texts":["one","two","three"]}"#,
    "one\ntwo\nthree"
)]
fn agent_builds_nonstreaming_user_messages(#[case] source: &str, #[case] expected: &str) {
    let inputs = serde_json::from_str(source).unwrap();
    let body = chat_body_from_inputs(&inputs, "agent", &Object::new()).unwrap();
    assert_eq!(body.model.as_deref(), Some("agent"));
    assert!(!body.stream);
    assert!(body.passthrough.is_empty());
    assert_eq!(body.messages.len(), 1);
    assert_eq!(body.messages[0].role, Role::User);
    assert_eq!(
        body.messages[0].content,
        Some(MessageContent::Text(expected.to_owned()))
    );
}

#[test]
fn agent_prefers_structured_messages_and_nests_metadata() {
    let inputs = serde_json::from_str(
        r#"{"structured_messages":[
        {"role":"system","content":"start","name":"support"},
        {"role":"user","content":[{"type":"text","text":"ask"}]}
    ],"texts":["ignore"]}"#,
    )
    .unwrap();
    let metadata =
        serde_json::from_str(r#"{"model":"metadata model","data":{"extra":true}}"#).unwrap();
    let body = chat_body_from_inputs(&inputs, "agent", &metadata).unwrap();
    assert_wire(
        &body,
        r#"{
            "model":"agent","stream":false,"messages":[
                {"role":"system","content":"start","name":"support"},
                {"role":"user","content":[{"type":"text","text":"ask"}]}
            ],"metadata":{"model":"metadata model","data":{"extra":true}}
        }"#,
    );
}

#[rstest]
#[case::text(GuardrailFailure::Http{status:400,detail:"detail".to_owned()},"detail")]
#[case::object(GuardrailFailure::HttpObject{status:400,detail:IndexMap::from([("reason".to_owned(),GuardrailValue::Null)])},r#"{"reason":null}"#)]
#[case::error_key(GuardrailFailure::HttpObject{status:400,detail:IndexMap::from([("error".to_owned(),GuardrailValue::Text("reason".to_owned()))])},"reason")]
#[case::plain(GuardrailFailure::Other("execution failed".to_owned()),"execution failed")]
fn agent_rejection_message_priorities(#[case] failure: GuardrailFailure, #[case] expected: &str) {
    assert_eq!(rejection_message(&failure), expected);
}

#[tokio::test]
async fn agent_returns_set_fields_and_appends_block_after_apply_errors() {
    let fixture = Fixture::default();
    fixture.answer(r#"{"id":"test","model":"test-model","system_fingerprint":null,"choices":[{"message":{"content":"I can't help with that","refusal":null}}],"_hidden_params":{"private":true}}"#);
    fixture.sandbox_reply(
        r#"{"action":"block","reason":"Response indicates the model rejected the user request."}"#,
    );
    let request = r#"{
        "agent_id":"chat","guardrail_names":["append","block"],
        "inputs_list":[{"texts":["ask"]}],"request_data":{"model":"meta"}
    }"#;
    let (status, body) = send(routes(fixture.state()), request).await;
    assert_eq!(status, StatusCode::OK);
    assert_body(
        &body,
        r#"{"results":[{
            "inputs":{"texts":["ask","append"]},
            "guardrail_errors":[{"guardrail_name":"block","message":"block failed"},{"guardrail_name":"response_rejection","message":"Response indicates the model rejected the user request."}],
            "agent_response":{"id":"test","model":"test-model","system_fingerprint":null,"choices":[{"message":{"content":"I can't help with that","refusal":null}}]}
        }]}"#,
    );
    assert_scan(&fixture.host);
    assert_chat_request(&fixture.chat);
}

fn assert_scan(host: &Sandbox) {
    let calls = mem::take(&mut *host.calls.lock().unwrap());
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].input_type, GuardrailInputType::Response);
    assert_wire(
        &calls[0].inputs,
        r#"{"texts":["I can't help with that"],"model":"test-model"}"#,
    );
    let context = serde_json::to_value(&calls[0].request_data).unwrap();
    assert_eq!(
        context["metadata"]["user_api_key_hash"],
        master_caller().principal.credential_ref.token_id.unwrap()
    );
}

fn assert_chat_request(chat: &Chat) {
    let sent = mem::take(&mut *chat.requests.lock().unwrap());
    assert_eq!(sent[0].1, "master_key");
    assert_wire(
        &sent[0].0,
        r#"{
            "model":"chat","messages":[{"role":"user","content":"ask\nappend"}],"stream":false,"metadata":{"model":"meta"}
        }"#,
    );
}

#[tokio::test]
async fn agent_readback_failure_keeps_answer_and_continues() {
    let fixture = Fixture::default();
    fixture.answer(r#"{"choices":[{"message":{"content":[{"type":"text","text":42}]}}]}"#);
    fixture.answer(r#"{"choices":[{"message":{"content":"yes"}}]}"#);
    fixture.sandbox_reply(r#"{"action":"allow"}"#);
    let (status, body) = send(
        routes(fixture.state()),
        r#"{"inputs_list":[{},{}],"agent_id":""}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let actual = serde_json::to_value(serde_json::from_slice::<Object>(&body).unwrap()).unwrap();
    let errors = &actual["results"][0]["guardrail_errors"];
    assert_eq!(errors[0]["guardrail_name"], "response_rejection");
    assert!(
        errors[0]["message"]
            .as_str()
            .unwrap()
            .contains("MessageContent")
    );
    assert_eq!(
        actual["results"][0]["agent_response"]["choices"][0]["message"]["content"][0]["text"],
        42_i64
    );
    assert_wire(&actual["results"][1]["guardrail_errors"], "[]");
    assert_eq!(fixture.host.calls.lock().unwrap().len(), 1);
    assert_eq!(fixture.host.loads.load(Ordering::SeqCst), 1);
}

#[test]
fn agent_preserves_nested_nulls_and_omissions() {
    let raw = r#"{
        "id":"a","object":"chat.completion","created":17,"model":"chat",
        "service_tier":null,"provider_extension":{"trace":true},"usage":{"total_tokens":8},
        "choices":[{"index":0,"finish_reason":null,"message":{
            "role":"assistant","content":null,"tool_calls":[
                {"type":"function","id":null,"function":{"name":null,"arguments":"{}"},"index":0},
                {"type":"function","function":{"arguments":"[]"}}
            ]
        }},{"index":1,"message":{"content":"done","tool_calls":null}}]
    }"#;
    let answer = serde_json::from_str::<AgentResponse>(raw).unwrap();
    assert_wire(&answer, raw);
}

#[rstest]
#[case::model(r#"{"model":42,"choices":[]}"#)]
#[case::choice(r#"{"choices":[{"index":"wrong"}]}"#)]
#[case::content(r#"{"choices":[{"message":{"content":42}}]}"#)]
#[case::tool(r#"{"choices":[{"message":{"tool_calls":[{"function":{"arguments":42}}]}}]}"#)]
fn agent_rejects_invalid_typed_fields(#[case] source: &str) {
    assert!(serde_json::from_str::<AgentResponse>(source).is_err());
}

#[tokio::test]
async fn route_builds_once_per_batch_and_wraps_each_request() {
    let fixture = Fixture::default();
    let app = routes(fixture.state());
    let batch = r#"{"agent_id":"bot","inputs_list":[{"texts":["first"]},{"texts":["second"]}]}"#;
    fixture.answer(r#"{"choices":[{"message":{"content":"one"}}]}"#);
    fixture.answer(r#"{"choices":[{"message":{"content":"two"}}]}"#);
    fixture.sandbox_reply(r#"{"action":"allow"}"#);
    fixture.sandbox_reply(r#"{"action":"allow"}"#);
    let (status, body) = send(app.clone(), batch).await;
    assert_eq!(status, StatusCode::OK);
    let actual = serde_json::to_value(serde_json::from_slice::<Object>(&body).unwrap()).unwrap();
    assert_eq!(
        actual["results"][0]["agent_response"]["choices"][0]["message"]["content"],
        "one"
    );
    assert_eq!(
        actual["results"][1]["agent_response"]["choices"][0]["message"]["content"],
        "two"
    );
    assert_eq!(fixture.host.calls.lock().unwrap().len(), 2);
    assert_eq!(fixture.host.loads.load(Ordering::SeqCst), 1);
    assert_eq!(fixture.ticks.load(Ordering::SeqCst), 2);
    fixture.answer(r#"{"choices":[]}"#);
    assert_eq!(
        send(app, r#"{"agent_id":"bot","inputs_list":[{}]}"#)
            .await
            .0,
        StatusCode::OK
    );
    assert_eq!(fixture.host.loads.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.ticks.load(Ordering::SeqCst), 4);
}

#[tokio::test]
async fn route_preserves_order_and_isolates_items_without_agent() {
    let fixture = Fixture::default();
    let state = fixture.state();
    *state.policies.lock().unwrap() = policies();
    let request = r#"{
        "inputs_list":[{"texts":["first"],"unknown":true},{"texts":["second"]}],
        "policy_names":["second"],"guardrail_names":["deny"],
        "input_type":"response","request_data":{"user":"me"}
    }"#;
    let (status, body) = send(routes(state), request).await;
    assert_eq!(status, StatusCode::OK);
    assert_body(
        &body,
        r#"{"results":[
            {"inputs":{"texts":["first","c"]},"guardrail_errors":[{"guardrail_name":"deny","message":"deny failed"}]},
            {"inputs":{"texts":["second","c"]},"guardrail_errors":[{"guardrail_name":"deny","message":"deny failed"}]}
        ]}"#,
    );
    assert_eq!(fixture.host.loads.load(Ordering::SeqCst), 0);
    let seen = mem::take(&mut *fixture.guards.seen.lock().unwrap());
    assert_eq!(seen.len(), 4);
    assert_eq!(seen[0].2, seen[2].2);
    assert_wire(&seen[0].2, r#"{"user":"me"}"#);
    assert!(
        seen.iter()
            .all(|(_, kind, _)| *kind == GuardrailInputType::Response)
    );
}

#[rstest]
#[case::empty(r#"{"agent_id":"chat","guardrail_names":["deny"],"inputs_list":[]}"#)]
#[case::missing(r#"{"inputs":{"texts":["no legacy check"]}}"#)]
#[tokio::test]
async fn route_empty_does_nothing(#[case] source: &str) {
    let fixture = Fixture::default();
    let (status, body) = send(routes(fixture.state()), source).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body.as_slice(), br#"{"results":[]}"#);
    assert_eq!(fixture.host.loads.load(Ordering::SeqCst), 0);
    assert!(fixture.guards.seen.lock().unwrap().is_empty());
    assert!(fixture.chat.requests.lock().unwrap().is_empty());
}

#[rstest]
#[case::bad_type(r#"{"input_type":"other"}"#)]
#[case::bad_list(r#"{"inputs_list":false}"#)]
#[case::bad_body("[]")]
#[case::bad_message(r#"{"agent_id":"test","inputs_list":[{"structured_messages":[{"role":"user","content":false}]}]}"#)]
#[tokio::test]
async fn route_shared_validation_error(#[case] source: &str) {
    let fixture = Fixture::default();
    let (status, body) = send(routes(fixture.state()), source).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        serde_json::from_slice::<Object>(&body)
            .unwrap()
            .contains_key("detail")
    );
    assert_eq!(fixture.ticks.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn route_requires_principal() {
    let request = Request::post(PATH).body(Body::from("{}")).unwrap();
    let response = routes(Fixture::default().state())
        .oneshot(request)
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn route_chat_http_failure_discards_prior_results_and_stops() {
    let fixture = Fixture::default();
    fixture.answer(r#"{"choices":[]}"#);
    fixture
        .chat
        .answers
        .lock()
        .unwrap()
        .push_back(Err(ComplianceFailure::Http {
            status: 404,
            detail: "unknown model".to_owned(),
        }));
    let (status, body) = send(
        routes(fixture.state()),
        r#"{"agent_id":"chat","inputs_list":[{},{},{}]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_body(
        &body,
        r#"{
            "error":{"message":"unknown model","type":"internal_server_error","param":null,"code":"404"}
        }"#,
    );
    assert_eq!(fixture.chat.requests.lock().unwrap().len(), 2);
    assert_eq!(fixture.ticks.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn route_preserves_chat_proxy_error_without_compiling() {
    let fixture = Fixture::default();
    let mut error = proxy_error(429, "busy".to_owned());
    error.error_type = "rate_limit_error".to_owned();
    error.param = Some("model".to_owned());
    fixture
        .chat
        .answers
        .lock()
        .unwrap()
        .push_back(Err(ComplianceFailure::Proxy(Box::new(error))));
    let (status, body) = send(
        routes(fixture.state()),
        r#"{"agent_id":"chat","inputs_list":[{}]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_body(
        &body,
        r#"{
            "error":{"message":"busy","type":"rate_limit_error","param":"model","code":"429"}
        }"#,
    );
    assert_eq!(fixture.host.loads.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn apply_live_runs_the_override_with_the_supplied_kind() {
    let registry = ToolPolicyRegistry {
        input_policies: BTreeMap::from([("fetch".to_owned(), ToolInputPolicy::Blocked)]),
        output_policies: BTreeMap::new(),
        blocked_tools_by_permission: BTreeMap::new(),
        initialized: true,
    };
    let guard = ToolPolicyGuardrail::new(
        GuardrailSettings::default(),
        false,
        Arc::new(StoreToolPolicies {
            registry: Arc::new(Mutex::new(registry)),
        }),
        Arc::new(AuthToolNames::new().unwrap()),
    )
    .unwrap();
    let live = LiveGuardrail::ToolPolicy(Box::new(guard));
    let inputs = serde_json::from_str(r#"{"tool_calls":[{"function":{"name":"fetch"}}]}"#).unwrap();
    let outcome = apply_live(
        &live,
        &inputs,
        &mut Object::new(),
        GuardrailInputType::Response,
    )
    .await;
    assert!(matches!(
        outcome,
        ApplyOutcome::Done(Err(GuardrailFailure::HttpObject { status: 400, .. }))
    ));
}

#[tokio::test]
async fn apply_debug_messages_identify_each_skip_and_failure() {
    let file = NamedTempFile::new().unwrap();
    let subscriber = fmt()
        .with_writer(Arc::new(file.reopen().unwrap()))
        .with_max_level(Level::DEBUG)
        .with_ansi(false)
        .finish();
    let _guard = set_default(subscriber);
    let request = decode_test_request(
        br#"{"policy_names":["policy"],"guardrail_names":["missing","inherited","deny"]}"#,
    )
    .unwrap();
    let result = Fixture::default()
        .state()
        .apply_policies(&request, GuardrailApiInputs::default())
        .await;
    assert_eq!(result.guardrail_errors.len(), 1);
    let log = fs::read_to_string(file.path()).unwrap();
    assert!(log.contains(
        "apply_policies: policy engine not initialized, skipping policy-resolved guardrails"
    ));
    assert!(log.contains("apply_policies: guardrail 'missing' not found, skipping"));
    assert!(log.contains("apply_policies: guardrail 'inherited' has no apply_guardrail, skipping"));
    assert!(log.contains("apply_policies: guardrail 'deny' failed: deny failed"));
}

#[tokio::test]
async fn agent_execution_failure_is_an_item_error() {
    let fixture = Fixture::default();
    fixture.answer(r#"{"choices":[{"message":{"content":"first"}}]}"#);
    fixture.answer(r#"{"choices":[{"message":{"content":"second"}}]}"#);
    fixture.sandbox_reply(r#"{"action":"block","reason":false}"#);
    fixture.sandbox_reply(r#"{"action":"allow"}"#);
    let (status, body) = send(
        routes(fixture.state()),
        r#"{"agent_id":"chat","inputs_list":[{},{}]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let actual = serde_json::to_value(serde_json::from_slice::<Object>(&body).unwrap()).unwrap();
    assert_wire(
        &actual["results"][0]["guardrail_errors"],
        r#"[{
            "guardrail_name":"response_rejection",
            "message":"custom code guardrail result field 'reason' must be text"
        }]"#,
    );
    assert_wire(&actual["results"][1]["guardrail_errors"], "[]");
}

struct BrokenHost;

impl ModuleHost for BrokenHost {
    fn load(
        &self,
        _program: &CompiledProgram,
        _globals: &SandboxGlobals,
    ) -> Result<Box<dyn LoadedModule>, SandboxError<LoadFailure>> {
        Err(SandboxError::Failed(LoadFailure::MissingFunction))
    }
}

#[tokio::test]
async fn route_guardrail_construction_failure_escapes_the_item() {
    let fixture = Fixture::default();
    let mut state = fixture.state();
    state.host = Arc::new(BrokenHost);
    fixture.answer(r#"{"choices":[]}"#);
    let (status, body) = send(routes(state), r#"{"agent_id":"bot","inputs_list":[{},{}]}"#).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let actual = serde_json::to_value(serde_json::from_slice::<Object>(&body).unwrap()).unwrap();
    assert_eq!(actual["error"]["code"], "500");
    assert!(
        actual["error"]["message"]
            .as_str()
            .unwrap()
            .contains("apply_guardrail")
    );
    assert_eq!(fixture.chat.requests.lock().unwrap().len(), 1);
}
