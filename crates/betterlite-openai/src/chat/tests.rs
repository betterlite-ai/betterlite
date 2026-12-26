#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::fs::read_to_string;
use std::path::PathBuf;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::mock_response::MockResponse;
use betterlite_config::sections::mock_response::selection::MockPermission;
use indexmap::IndexMap;
use rstest::rstest;
use serde_json::Value;
use tracing::subscriber::with_default;

use super::response::{
    AssistantMessage, ChatChoice, ChatResponse, ChatUsage, MessageProviderFields,
};
use super::{
    ChatRequest, FunctionCall, MessageContent, RequestError, Role, Stop, ToolCall, ToolChoice,
    choice_finish_reason, client_mock, mock_model,
};
use crate::chat::deployment::request_params::merged_request;
use crate::chat::deployment::{ChatDeployment, OpenAiDefaults};

#[test]
fn parses_typed_fields_and_keeps_unknown_parameters_for_forwarding() {
    let body = br#"{"messages":[{"role":"user","content":[{"type":"text","text":"hi"}],"cache_control":{"type":"ephemeral"}}],"stop":"\n","tool_choice":"auto","n":2,"temperature":1,"vendor_flag":true}"#;
    let request = ChatRequest::parse(body).unwrap();
    assert_eq!(request.model, None);
    assert_eq!(request.choice_count, Some(2));
    assert_eq!(request.stop, Some(Stop::One("\n".to_owned())));
    assert_eq!(
        request.tool_choice,
        Some(ToolChoice::Mode("auto".to_owned()))
    );
    let message = request.messages.first().unwrap();
    assert_eq!(message.role, Role::User);
    assert!(matches!(message.content, Some(MessageContent::Parts(_))));
    assert_eq!(
        message.passthrough.keys().collect::<Vec<_>>(),
        ["cache_control"]
    );
    assert_eq!(
        request.passthrough.keys().collect::<Vec<_>>(),
        ["vendor_flag"]
    );
    let written = serde_json::to_value(&request).unwrap();
    assert_eq!(written.get("temperature").unwrap(), 1_u64);
    assert_eq!(written.get("n").unwrap(), 2_u64);
}

#[rstest]
#[case::api_base("api_base")]
#[case::mock_delay("mock_delay")]
#[case::mock_timeout("mock_timeout")]
#[case::timeout("timeout")]
fn refuses_litellm_request_keys_it_does_not_act_on(#[case] name: &str) {
    let body = format!(r#"{{"model":"m","messages":[],"{name}":"x"}}"#);
    let error = ChatRequest::parse(body.as_bytes()).unwrap_err();
    assert!(matches!(error, RequestError::Unsupported { name: refused } if refused == name));
}

fn allowed() -> MockPermission {
    MockPermission {
        allow_client_mock_response: true,
    }
}

#[test]
fn decodes_allowed_client_mock_fields() {
    let body = br#"{"model":"m","messages":[],"mock_response":"client","mock_tool_calls":[]}"#;
    let request = ChatRequest::parse(body).unwrap();
    let (response, calls) = client_mock(&request.passthrough, allowed()).expect("mock fields");
    assert_eq!(response, Some(MockResponse::Text(String::from("client"))));
    assert_eq!(calls, Some(Vec::new()));
}

#[test]
fn decodes_a_client_tool_call_with_litellm_defaults() {
    let body = br#"{"model":"m","messages":[],"mock_tool_calls":[{"index":0,"function":{"name":"f","parameters":{"a":1}}}]}"#;
    let request = ChatRequest::parse(body).unwrap();
    let (_, calls) = client_mock(&request.passthrough, allowed()).expect("tool calls");
    let call = &calls.expect("tool calls")[0];
    assert_eq!(call.id, None);
    assert_eq!(call.kind, None);
    assert_eq!(call.function.arguments.as_deref(), Some(r#"{"a":1}"#));
}

fn capture_warnings<T, F>(run: F) -> (T, String)
where
    F: FnOnce() -> T,
{
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let result = with_default(subscriber, run);
    (result, read_to_string(log.path()).unwrap())
}

#[test]
fn encodes_object_arguments_as_json_text() {
    let body = br#"{"model":"m","messages":[],"mock_tool_calls":[{"function":{"name":"f","arguments":{"a":1}}}]}"#;
    let request = ChatRequest::parse(body).unwrap();
    let (_, calls) = client_mock(&request.passthrough, allowed()).expect("tool calls");
    let call = &calls.expect("tool calls")[0];
    assert_eq!(call.function.arguments.as_deref(), Some(r#"{"a":1}"#));
}
#[test]
fn a_null_client_mock_field_reads_as_absent() {
    let body = br#"{"model":"m","messages":[],"mock_response":null,"mock_tool_calls":null}"#;
    let request = ChatRequest::parse(body).unwrap();
    let (response, calls) = client_mock(&request.passthrough, allowed()).expect("null fields");
    assert_eq!(response, None);
    assert_eq!(calls, None);
}

#[rstest]
#[case::null_arguments(r#"{"function":{"name":"f","arguments":null}}"#, "")]
#[case::null_arguments_with_parameters(
    r#"{"function":{"name":"f","arguments":null,"parameters":{"a":1}}}"#,
    r#"{"a":1}"#
)]
#[case::arguments_win_over_parameters(
    r#"{"function":{"name":"f","arguments":"{}","parameters":{"a":1}}}"#,
    "{}"
)]
#[case::extra_function_keys_are_ignored(
    r#"{"function":{"name":"f","arguments":"{}","description":"d"}}"#,
    "{}"
)]
fn function_arguments_follow_litellm(#[case] call: &str, #[case] arguments: &str) {
    let body = format!(r#"{{"model":"m","messages":[],"mock_tool_calls":[{call}]}}"#);
    let request = ChatRequest::parse(body.as_bytes()).unwrap();
    let (_, calls) = client_mock(&request.passthrough, allowed()).expect("tool calls");
    let decoded = &calls.expect("tool calls")[0];
    assert_eq!(decoded.function.arguments.as_deref(), Some(arguments));
}

#[test]
fn a_client_tool_call_index_is_ignored() {
    let body = br#"{"model":"m","messages":[],"mock_tool_calls":[{"index":2,"function":{"name":"f","arguments":"{}"}}]}"#;
    let request = ChatRequest::parse(body).unwrap();
    let (_, calls) = client_mock(&request.passthrough, allowed()).expect("tool calls");
    assert_eq!(
        calls.expect("tool calls")[0].function.arguments.as_deref(),
        Some("{}")
    );
}

#[test]
fn a_client_tool_call_without_a_name_is_a_body_error() {
    let body =
        br#"{"model":"m","messages":[],"mock_tool_calls":[{"function":{"arguments":"{}"}}]}"#;
    let request = ChatRequest::parse(body).unwrap();
    client_mock(&request.passthrough, allowed()).expect_err("a nameless tool call");
}

#[test]
fn a_denied_client_mock_field_is_stripped_with_a_warning() {
    let choices: Value = serde_json::from_str(r#"{"choices": [{"logprobs": null}]}"#).unwrap();
    let calls: Value = serde_json::from_str(r#"[{"function": {"arguments": "{}"}}]"#).unwrap();
    let fields = IndexMap::from([
        (String::from("mock_response"), choices),
        (String::from("mock_tool_calls"), calls),
    ]);
    let (stripped, warnings) = capture_warnings(|| client_mock(&fields, MockPermission::default()));
    assert_eq!(stripped.expect("strip"), (None, None));
    assert!(warnings.contains("mock_response"), "{warnings}");
    assert!(warnings.contains("mock_tool_calls"), "{warnings}");
}

#[rstest]
#[case::not_json("{")]
#[case::unknown_role(r#"{"messages":[{"role":"robot","content":"hi"}]}"#)]
#[case::no_messages(r#"{"model":"m"}"#)]
fn refuses_bodies_that_are_not_chat_requests(#[case] body: &str) {
    let error = ChatRequest::parse(body.as_bytes()).unwrap_err();
    assert!(matches!(error, RequestError::Body { .. }));
}

#[rstest]
fn replays_the_chat_request_corpus(#[files("fuzz/corpus/chat_request/*")] path: PathBuf) {
    let bytes = fs::read(path).unwrap();
    let _parsed = ChatRequest::parse(&bytes);
}

#[rstest]
#[case::prefixed("openai/gpt-4o", "gpt-4o")]
#[case::bare("gpt-4o", "gpt-4o")]
#[case::nested("azure/eu/gpt-4o", "eu/gpt-4o")]
fn mock_model_strips_the_provider_prefix(#[case] given: &str, #[case] expected: &str) {
    assert_eq!(mock_model(given), expected);
}

#[rstest]
#[case::absent(None, "stop", None)]
#[case::kept(Some("stop"), "stop", None)]
#[case::mapped(Some("max_tokens"), "length", Some("max_tokens"))]
#[case::tool_use(Some("tool_use"), "tool_calls", Some("tool_use"))]
fn choice_finish_reason_keeps_the_raw_value_when_mapped(
    #[case] given: Option<&str>,
    #[case] expected: &str,
    #[case] native: Option<&str>,
) {
    let (reason, extra) = choice_finish_reason(given);
    assert_eq!(reason, expected);
    let kept = extra.get("native_finish_reason").and_then(Value::as_str);
    assert_eq!(kept, native);
    assert_eq!(extra.len(), usize::from(native.is_some()));
}

fn family_answer(extra: IndexMap<String, Value>, calls: Option<Vec<ToolCall>>) -> ChatResponse {
    ChatResponse {
        id: String::from("c1"),
        object: String::from("chat.completion"),
        created: 7,
        model: String::from("m"),
        choices: vec![ChatChoice {
            index: 0,
            message: AssistantMessage {
                role: String::from("assistant"),
                content: Some(String::from("hi")),
                tool_calls: calls,
                annotations: None,
                audio: None,
                refusal: None,
                reasoning_content: None,
                provider_specific_fields: MessageProviderFields::default(),
            },
            finish_reason: Some(String::from("stop")),
            logprobs: None,
            provider_specific_fields: BTreeMap::new(),
        }],
        usage: ChatUsage::default(),
        system_fingerprint: None,
        service_tier: None,
        extra,
    }
}

const CITATION: &str = r#"[{"start":0,"end":2,"text":"hi"}]"#;

fn citation(value: Value) -> IndexMap<String, Value> {
    IndexMap::from([(String::from("citations"), value)])
}

fn shaped_call(name: Option<&str>) -> ToolCall {
    ToolCall {
        id: String::from("call-1"),
        kind: String::from("function"),
        function: FunctionCall {
            name: name.map(str::to_owned),
            arguments: String::from("{}"),
        },
        passthrough: IndexMap::from([
            (String::from("index"), Value::from(0_u32)),
            (
                String::from("custom"),
                serde_json::from_str(r#"{"x":1}"#).unwrap(),
            ),
        ]),
    }
}

fn written(answer: &ChatResponse) -> Value {
    serde_json::from_str(&serde_json::to_string(answer).unwrap()).unwrap()
}

#[derive(Clone, Copy, Debug)]
enum Shape {
    CitationsTopLevel,
    CitationsAbsent,
    ExtraNotReadFromABody,
    ToolCallPassthrough,
    NullFunctionName,
}

impl Shape {
    fn respond(self) -> ChatResponse {
        match self {
            Self::CitationsTopLevel => {
                family_answer(citation(serde_json::from_str(CITATION).unwrap()), None)
            }
            Self::CitationsAbsent | Self::ExtraNotReadFromABody => {
                family_answer(IndexMap::new(), None)
            }
            Self::ToolCallPassthrough => {
                family_answer(IndexMap::new(), Some(vec![shaped_call(Some("f"))]))
            }
            Self::NullFunctionName => family_answer(IndexMap::new(), Some(vec![shaped_call(None)])),
        }
    }

    fn check(self) {
        match self {
            Self::CitationsTopLevel => {
                let listed = written(&self.respond());
                assert_eq!(
                    listed.get("citations"),
                    Some(&serde_json::from_str(CITATION).unwrap())
                );
                let null = written(&family_answer(citation(Value::Null), None));
                assert_eq!(null.get("citations"), Some(&Value::Null));
            }
            Self::CitationsAbsent => {
                let absent = written(&self.respond());
                assert!(absent.get("citations").is_none());
            }
            Self::ExtraNotReadFromABody => {
                let body: ChatResponse = serde_json::from_str(
                    r#"{"id":"c1","object":"chat.completion","created":7,"model":"m","choices":[],"citations":[{"text":"hi"}]}"#,
                )
                .unwrap();
                assert!(body.extra.is_empty());
            }
            Self::ToolCallPassthrough => {
                let json = written(&self.respond());
                let call = &json["choices"][0]["message"]["tool_calls"][0];
                assert_eq!(call.get("index"), Some(&Value::from(0_u32)));
                assert_eq!(call["custom"]["x"], 1_u32);
                assert!(call.get("passthrough").is_none());
            }
            Self::NullFunctionName => {
                let json = written(&self.respond());
                let function = &json["choices"][0]["message"]["tool_calls"][0]["function"];
                assert!(function.get("name").is_none());
                assert_eq!(function.get("arguments"), Some(&Value::from("{}")));
            }
        }
    }
}

#[rstest]
#[case::citations_top_level(Shape::CitationsTopLevel)]
#[case::citations_absent(Shape::CitationsAbsent)]
#[case::extra_not_read_from_a_body(Shape::ExtraNotReadFromABody)]
#[case::tool_call_passthrough(Shape::ToolCallPassthrough)]
#[case::null_function_name(Shape::NullFunctionName)]
fn chat_shape_fields(#[case] shape: Shape) {
    shape.check();
}

const EVERY_PARAM_DEPLOYMENT: &str = r#"
model_list:
  - model_name: "g"
    litellm_params:
      model: "openai/up"
      api_key: "k"
      reasoning_effort: "low"
      temperature: 0.2
      top_p: 0.9
      "n": 2
      stop: ["END"]
      max_tokens: 50
      max_completion_tokens: 60
      presence_penalty: 0.5
      frequency_penalty: 0.25
      logit_bias:
        "50256": -100
      user: "alice"
      response_format:
        type: "json_object"
      seed: 7
      tools:
        - type: "function"
          function:
            name: "lookup"
      tool_choice: "auto"
      parallel_tool_calls: false
      logprobs: true
      top_logprobs: 3
      modalities: ["text"]
      prediction:
        type: "content"
        content: "hi"
      audio:
        voice: "alloy"
        format: "wav"
      functions:
        - name: "lookup"
      function_call: "auto"
      thinking:
        type: "enabled"
        budget_tokens: 1024
      web_search_options:
        search_context_size: "low"
      service_tier: "auto"
      prompt_cache_key: "cache-key"
      prompt_cache_retention: "24h"
      safety_identifier: "user-1"
      verbosity: "low"
      store: true
      metadata:
        team: "core"
"#;

fn chat_deployment(source: &str) -> ChatDeployment {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load(source).unwrap();
    let defaults = OpenAiDefaults {
        request_timeout: None,
        api_bases: Vec::new(),
        api_keys: Vec::new(),
        organization: None,
        global_drop_params: false,
    };
    let declared = config.model_list.first().unwrap();
    let mut resolved = ChatDeployment::resolve(declared, &defaults).unwrap();
    resolved.request_params = config
        .sections
        .deployment_request_params
        .deployments
        .first()
        .cloned()
        .unwrap_or_default();
    resolved
}

#[test]
fn every_deployment_request_param_reaches_the_merged_request() {
    let deployment = chat_deployment(EVERY_PARAM_DEPLOYMENT);
    let request = ChatRequest::parse(br#"{"model":"g","messages":[]}"#).unwrap();
    let written = serde_json::to_value(merged_request(&deployment, &request)).unwrap();
    let expected = serde_json::from_str::<Value>(
        r#"{"model":"g","messages":[],"stream":false,"reasoning_effort":"low","temperature":0.2,"top_p":0.9,"presence_penalty":0.5,"frequency_penalty":0.25,"n":2,"max_tokens":50,"max_completion_tokens":60,"seed":7,"logprobs":true,"top_logprobs":3,"user":"alice","service_tier":"auto","parallel_tool_calls":false,"stop":["END"],"logit_bias":{"50256":-100},"response_format":{"type":"json_object"},"tools":[{"type":"function","function":{"name":"lookup"}}],"tool_choice":"auto","modalities":["text"],"prediction":{"type":"content","content":"hi"},"audio":{"voice":"alloy","format":"wav"},"functions":[{"name":"lookup"}],"function_call":"auto","thinking":{"type":"enabled","budget_tokens":1024},"web_search_options":{"search_context_size":"low"},"prompt_cache_key":"cache-key","prompt_cache_retention":"24h","safety_identifier":"user-1","verbosity":"low","store":true,"metadata":{"team":"core"}}"#,
    )
    .unwrap();
    assert_eq!(written, expected);
}

const EVERY_PARAM_REQUEST: &str = r#"{"model":"g","messages":[],"stream":false,"reasoning_effort":"high","temperature":0.7,"top_p":0.5,"n":3,"stop":"STOP","max_tokens":60,"max_completion_tokens":70,"presence_penalty":0.1,"frequency_penalty":0.2,"logit_bias":{"50257":5},"user":"bob","response_format":{"type":"text"},"seed":8,"tools":[{"type":"function","function":{"name":"g"}}],"tool_choice":"none","parallel_tool_calls":true,"logprobs":false,"top_logprobs":4,"modalities":["audio"],"prediction":{"type":"content","content":"bye"},"audio":{"voice":"echo","format":"mp3"},"functions":[{"name":"g"}],"function_call":"none","thinking":{"type":"disabled"},"web_search_options":{"search_context_size":"high"},"service_tier":"default","prompt_cache_key":"other-key","prompt_cache_retention":"1h","safety_identifier":"user-2","verbosity":"high","store":false,"metadata":{"team":"other"}}"#;

#[test]
fn the_request_keeps_every_key_the_deployment_also_sets() {
    let deployment = chat_deployment(EVERY_PARAM_DEPLOYMENT);
    let request = ChatRequest::parse(EVERY_PARAM_REQUEST.as_bytes()).unwrap();
    let written = serde_json::to_value(merged_request(&deployment, &request)).unwrap();
    let expected = serde_json::from_str::<Value>(EVERY_PARAM_REQUEST).unwrap();
    assert_eq!(written, expected);
}

// a choice the decode found reasoning for takes it, and a choice without one keeps what the provider sent
#[test]
fn reasoned_reply_sets_reasoning_per_choice() {
    let reply: ChatResponse = serde_json::from_str(
        r#"{"id":"r","object":"chat.completion","created":1,"model":"m","choices":[{"index":0,"message":{"role":"assistant","content":"a"},"finish_reason":"stop"},{"index":1,"message":{"role":"assistant","content":"b","reasoning_content":"kept"},"finish_reason":"stop"},{"index":2,"message":{"role":"assistant","content":"c"},"finish_reason":"stop"}]}"#,
    )
    .unwrap();
    let reasoned = reply.with_reasoning(vec![Some(String::from("thought")), None, None]);
    let written = serde_json::to_value(&reasoned).unwrap();
    let choices = &written["choices"];
    assert_eq!(choices[0]["message"]["reasoning_content"], "thought");
    assert_eq!(choices[1]["message"]["reasoning_content"], "kept");
    assert!(choices[2]["message"].get("reasoning_content").is_none());
}
