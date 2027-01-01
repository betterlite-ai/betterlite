#![cfg(test)]

use std::collections::BTreeMap;
use std::str::FromStr as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::complexity_scoring as scoring_section;
use betterlite_config::sections::jev_classifier as jev_section;
use betterlite_config::types::ProxyTrust;
use betterlite_error::error::details::{TimeoutDetails, TimeoutStatus};
use betterlite_error::error::{ErrorClass, ErrorContext};
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::decisions::Json;
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::ChatMessage;
use betterlite_router::capability_classifier::call::{CapabilityCall, CapabilityCompletion};
use betterlite_router::capability_forecast::config::ResponseFormat;
use betterlite_router::capability_forecast::prompt::response_format;
use betterlite_router::classifier_context::native::{NativePayload, ReasoningOverride};
use betterlite_router::classifier_context::settings::ContextSettings;
use betterlite_router::classifier_verdict::call::RequestKwargs;
use betterlite_router::classifier_verdict::response_format::tier_classification_format;
use betterlite_router::complexity_scoring::classify::Scorer;
use betterlite_router::complexity_scoring::config::Config as ScoringConfig;
use betterlite_router::jev_classifier::service::{JevClassifierService, JevServiceDeps};
use betterlite_router::jev_classifier::settings::{Settings, SettingsInputs, Transport};
use betterlite_router::jev_classifier::transport::{
    JevCall, JevDispatch, JevHttpCall, JevReply, JevTransport as _, JevTransportError,
};
use betterlite_router::jev_classifier::wire::{ChoiceType, JevChoiceQuestion, JevSystemOneRequest};
use betterlite_router::llm_classifier::call::{
    ClassifierCall, ClassifierCallError, ClassifierCompletion, ClassifierReply,
};
use betterlite_router::llm_classifier::service::ClassifierRequest;
use betterlite_router::tier_definitions::checks::ClassifierFallback;
use betterlite_router::tier_definitions::model::{TierModelEntry, TierPool, TierSet};
use betterlite_router::two_solver_classifier::call::{SolverCall, SolverCompletion};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::GenericOutcome;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;

use super::jev::{DecisionsRouter, JevClient, RouterJevTransport};
use super::reply::{chat_reply, responses_reply};
use super::{ClassifierRouter, RouterClassifier};

const VERDICT: &str = "{\"tier\": \"SIMPLE\"}";
const CHAT_BODY: &str = r#"{"choices": [{"message": {"role": "assistant", "content": "{\"tier\": \"SIMPLE\"}"}}], "_hidden_params": {"response_cost": 0.0003}}"#;
const RESPONSES_BODY: &str = r#"{"output": [{"type": "reasoning", "content": [{"type": "output_text", "text": "skipped"}]}, {"type": "message", "content": [{"type": "output_text", "text": "{\"tier\": "}, {"type": "refusal", "refusal": "no"}]}, {"type": "message", "content": [{"type": "output_text", "text": "\"COMPLEX\"}"}]}], "_hidden_params": {"response_cost": 0.0003}}"#;
const CONTROLS: [&str; 8] = [
    "model",
    "stream",
    "timeout",
    "num_retries",
    "disable_fallbacks",
    "metadata",
    "proxy_server_request",
    "turn_off_message_logging",
];
const NATIVE_KEYS: [&str; 6] = [
    "input",
    "instructions",
    "text",
    "store",
    "_require_encrypted_task_support",
    "reasoning",
];

enum Answer {
    Body(&'static str),
    Fail(ErrorClass),
}

struct Recording {
    answer: Answer,
    calls: Mutex<Vec<(&'static str, RequestMap)>>,
}

impl Recording {
    fn new(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            answer,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn record(&self, leg: &'static str, request: RequestMap) {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((leg, request));
    }

    fn only_call(&self) -> (&'static str, RequestMap) {
        let calls = self.calls.lock().unwrap_or_else(PoisonError::into_inner);
        assert_eq!(calls.len(), 1, "the classifier calls its router once");
        calls[0].clone()
    }
}

#[async_trait]
impl ClassifierRouter for Recording {
    async fn acompletion(&self, request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        self.record("acompletion", request);
        match &self.answer {
            Answer::Body(body) => Ok(AsyncAnswer::Response(Box::new(json(body)))),
            Answer::Fail(class) => Err(RouterError::from(class.clone())),
        }
    }

    async fn aresponses(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.record("aresponses", request);
        match &self.answer {
            Answer::Body(body) => Ok(GenericOutcome::Json(json(body))),
            Answer::Fail(class) => Err(GenericError::from(class.clone())),
        }
    }
}

fn json(source: &str) -> Json {
    serde_json::from_value(serde_json::from_str(source).unwrap()).unwrap()
}

fn text(request: &RequestMap, key: &str) -> String {
    serde_json::to_string(request.get(key).unwrap()).unwrap()
}

fn keys(request: &RequestMap) -> Vec<&str> {
    request.keys().map(String::as_str).collect()
}

fn expected_keys(payload: &[&'static str]) -> Vec<&'static str> {
    let mut expected = CONTROLS.to_vec();
    expected.extend_from_slice(payload);
    expected.push("litellm_session_id");
    expected.push("litellm_trace_id");
    expected
}

fn classifier(router: &Arc<Recording>) -> RouterClassifier {
    let shared: Arc<Recording> = Arc::clone(router);
    RouterClassifier { router: shared }
}

fn kwargs(source: &str) -> RequestKwargs {
    serde_json::from_value(serde_json::from_str(source).unwrap()).unwrap()
}

fn messages() -> Vec<ChatMessage> {
    serde_json::from_str(
        r#"[{"role": "system", "content": "rubric"}, {"role": "user", "content": "hello"}]"#,
    )
    .unwrap()
}

fn native() -> NativePayload {
    NativePayload {
        input: vec![
            json(r#"{"role": "user", "content": [{"type": "input_text", "text": "hello"}]}"#),
            json(r#"{"type": "agent_message", "id": "item-1"}"#),
        ],
        instructions: Some("rubric".to_owned()),
        text: Some(json(
            r#"{"format": {"type": "json_schema", "name": "tier"}}"#,
        )),
        store: false,
        require_encrypted_task_support: true,
        reasoning: Some(ReasoningOverride {
            effort: "low".to_owned(),
        }),
    }
}

fn classifier_call(payload: Option<NativePayload>, effort: Option<&str>) -> ClassifierCall {
    ClassifierCall {
        model: "gpt-4o".to_owned(),
        messages: messages(),
        response_format: tier_classification_format(&["SIMPLE", "COMPLEX"]),
        reasoning_effort: effort.map(str::to_owned),
        native: payload,
        timeout: Duration::from_millis(2500),
        metadata: kwargs(r#"{"internal_call_origin": "autorouter_classifier"}"#),
        proxy_server_request: json(
            r#"{"originating_request_masked": null, "body": {"model": "gpt-4o"}}"#,
        ),
        turn_off_message_logging: None,
        session: serde_json::from_str(
            r#"{"litellm_session_id": "session-1", "litellm_trace_id": "trace-1"}"#,
        )
        .unwrap(),
    }
}

fn capability_call(payload: Option<NativePayload>) -> CapabilityCall {
    let call = classifier_call(payload, None);
    CapabilityCall {
        model: call.model,
        messages: call.messages,
        response_format: ResponseFormat::JsonSchema,
        max_output_tokens: 4096,
        reasoning_effort: None,
        native: call.native,
        timeout: call.timeout,
        metadata: call.metadata,
        proxy_server_request: call.proxy_server_request,
        turn_off_message_logging: Some(true),
        session: call.session,
    }
}

fn context(message: &str) -> ErrorContext {
    ErrorContext {
        message: message.to_owned(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }
}

fn timeout_class() -> ErrorClass {
    ErrorClass::Timeout(Box::new(TimeoutDetails {
        context: context("the provider timed out"),
        original_status: TimeoutStatus::default(),
    }))
}

fn cost(text: &str) -> Decimal {
    Decimal::from_str(text).unwrap()
}

#[tokio::test]
async fn classifier_chat_call_sends_the_litellm_request() {
    let router = Recording::new(Answer::Body(CHAT_BODY));
    let call = classifier_call(None, None);
    let reply = ClassifierCompletion::complete(&classifier(&router), &call)
        .await
        .unwrap();
    assert_eq!(reply.content, VERDICT);
    assert_eq!(reply.cost, Some(cost("0.0003")));
    let (leg, request) = router.only_call();
    assert_eq!(leg, "acompletion");
    assert_eq!(
        keys(&request),
        expected_keys(&["messages", "response_format"])
    );
    assert_eq!(text(&request, "model"), r#""gpt-4o""#);
    assert_eq!(text(&request, "stream"), "false");
    assert_eq!(text(&request, "timeout"), "2.5");
    assert_eq!(text(&request, "num_retries"), "0");
    assert_eq!(text(&request, "disable_fallbacks"), "true");
    assert_eq!(
        text(&request, "metadata"),
        r#"{"internal_call_origin":"autorouter_classifier"}"#
    );
    assert_eq!(
        request.get("proxy_server_request"),
        Some(&call.proxy_server_request)
    );
    assert_eq!(text(&request, "turn_off_message_logging"), "null");
    assert_eq!(
        text(&request, "messages"),
        serde_json::to_string(&call.messages).unwrap()
    );
    assert_eq!(
        text(&request, "response_format"),
        serde_json::to_string(&call.response_format).unwrap()
    );
    assert_eq!(text(&request, "litellm_session_id"), r#""session-1""#);
    assert_eq!(text(&request, "litellm_trace_id"), r#""trace-1""#);
}

#[tokio::test]
async fn classifier_chat_call_sends_the_reasoning_effort_when_set() {
    let router = Recording::new(Answer::Body(CHAT_BODY));
    let call = classifier_call(None, Some("low"));
    ClassifierCompletion::complete(&classifier(&router), &call)
        .await
        .unwrap();
    let (_leg, request) = router.only_call();
    assert_eq!(
        keys(&request),
        expected_keys(&["messages", "response_format", "reasoning_effort"])
    );
    assert_eq!(text(&request, "reasoning_effort"), r#""low""#);
}

#[tokio::test]
async fn classifier_json_object() {
    let router = Recording::new(Answer::Body(CHAT_BODY));
    let mut call = capability_call(None);
    call.response_format = ResponseFormat::JsonObject;
    call.reasoning_effort = Some("medium".to_owned());
    call.turn_off_message_logging = Some(false);
    CapabilityCompletion::complete(&classifier(&router), &call)
        .await
        .unwrap();
    let (_, request) = router.only_call();
    assert_eq!(
        text(&request, "response_format"),
        r#"{"type":"json_object"}"#
    );
    assert_eq!(text(&request, "reasoning_effort"), r#""medium""#);
    assert_eq!(text(&request, "turn_off_message_logging"), "false");
}

#[tokio::test]
async fn classifier_capability_call_adds_max_tokens() {
    let router = Recording::new(Answer::Body(CHAT_BODY));
    let call = capability_call(None);
    let reply = CapabilityCompletion::complete(&classifier(&router), &call)
        .await
        .unwrap();
    assert_eq!(reply.content, VERDICT);
    let (leg, request) = router.only_call();
    assert_eq!(leg, "acompletion");
    assert_eq!(
        keys(&request),
        expected_keys(&["messages", "response_format", "max_tokens"])
    );
    assert_eq!(text(&request, "max_tokens"), "4096");
    assert_eq!(text(&request, "turn_off_message_logging"), "true");
    assert_eq!(
        text(&request, "response_format"),
        serde_json::to_string(&response_format(ResponseFormat::JsonSchema)).unwrap()
    );
}

#[tokio::test]
async fn classifier_native_call_goes_to_aresponses() {
    let router = Recording::new(Answer::Body(RESPONSES_BODY));
    let call = classifier_call(Some(native()), Some("low"));
    let reply = ClassifierCompletion::complete(&classifier(&router), &call)
        .await
        .unwrap();
    assert_eq!(
        reply,
        ClassifierReply {
            content: "{\"tier\": \"COMPLEX\"}".to_owned(),
            cost: Some(cost("0.0003")),
        }
    );
    let (leg, request) = router.only_call();
    assert_eq!(leg, "aresponses");
    assert_eq!(keys(&request), expected_keys(&NATIVE_KEYS));
    assert_eq!(text(&request, "instructions"), r#""rubric""#);
    assert_eq!(text(&request, "store"), "false");
    assert_eq!(text(&request, "_require_encrypted_task_support"), "true");
    assert_eq!(text(&request, "reasoning"), r#"{"effort":"low"}"#);
    assert_eq!(request.get("text"), native().text.as_ref());
    assert_eq!(
        text(&request, "input"),
        serde_json::to_string(&native().input).unwrap()
    );
}

#[rstest]
#[case::empty(r#"{"output": []}"#, "")]
#[case::no_text(
    r#"{"output":[{"type":"message","content":[{"type":"output_text","text":null},{"type":"refusal","text":"ignored"}]}]}"#,
    ""
)]
#[case::parts_in_order(
    r#"{"output":[{"type":"message","content":[{"type":"output_text","text":"one"},{"type":"output_text","text":"two"}]},{"type":"message","content":[{"type":"output_text","text":"three"}]}]}"#,
    "onetwothree"
)]
#[tokio::test]
async fn classifier_native_text(#[case] body: &'static str, #[case] expected: &str) {
    let router = Recording::new(Answer::Body(body));
    let mut task = native();
    task.reasoning = None;
    let call = classifier_call(Some(task), None);
    let reply = ClassifierCompletion::complete(&classifier(&router), &call)
        .await
        .unwrap();
    assert_eq!(reply.content, expected);
    assert_eq!(reply.cost, None);
    let (_, request) = router.only_call();
    assert!(!request.contains_key("reasoning"));
    assert!(!request.contains_key("reasoning_effort"));
}

#[tokio::test]
async fn classifier_native_capability_call_adds_max_output_tokens() {
    let router = Recording::new(Answer::Body(RESPONSES_BODY));
    let call = capability_call(Some(native()));
    let reply = CapabilityCompletion::complete(&classifier(&router), &call)
        .await
        .unwrap();
    assert_eq!(reply.content, "{\"tier\": \"COMPLEX\"}");
    let (leg, request) = router.only_call();
    assert_eq!(leg, "aresponses");
    let mut payload = NATIVE_KEYS.to_vec();
    payload.push("max_output_tokens");
    assert_eq!(keys(&request), expected_keys(&payload));
    assert_eq!(text(&request, "max_output_tokens"), "4096");
}

#[rstest]
#[case::null_content_and_bool_cost(
    r#"{"choices": [{"message": {"content": null}}], "_hidden_params": {"response_cost": true}}"#,
    "",
    None
)]
#[case::missing_content_and_text_cost(
    r#"{"choices": [{"message": {}}], "_hidden_params": {"response_cost": "0.1"}}"#,
    "",
    None
)]
#[case::exponent_cost(
    r#"{"choices": [{"message": {"content": "x"}}], "_hidden_params": {"response_cost": 1.52587890625e-05}}"#,
    "x",
    Some(cost("0.0000152587890625"))
)]
#[case::precise_cost_and_first_choice(
    r#"{"choices":[{"message":{"content":"first"}},{"message":{"content":"second"}}],"_hidden_params":{"response_cost":0.001234567890123456789}}"#,
    "first",
    Some(cost("0.001234567890123456789"))
)]
#[case::integer_cost(
    r#"{"choices":[{"message":{"content":"x"}}],"_hidden_params":{"response_cost":9007199254740993}}"#,
    "x",
    Some(cost("9007199254740993"))
)]
#[case::zero_cost(
    r#"{"choices":[{"message":{}}],"_hidden_params":{"response_cost":0}}"#,
    "",
    Some(Decimal::ZERO)
)]
#[case::missing_cost(r#"{"choices":[{"message":{}}],"_hidden_params":{}}"#, "", None)]
#[case::invalid_hidden(r#"{"choices":[{"message":{}}],"_hidden_params":false}"#, "", None)]
#[case::no_hidden_params(r#"{"choices": [{"message": {"content": "x"}}]}"#, "x", None)]
#[tokio::test]
async fn classifier_chat_reply_reads_content_and_cost(
    #[case] body: &'static str,
    #[case] content: &str,
    #[case] expected_cost: Option<Decimal>,
) {
    let router = Recording::new(Answer::Body(body));
    let reply = ClassifierCompletion::complete(&classifier(&router), &classifier_call(None, None))
        .await
        .unwrap();
    assert_eq!(
        reply,
        ClassifierReply {
            content: content.to_owned(),
            cost: expected_cost,
        }
    );
}

#[rstest]
#[case::fractional_zeros("0.000300000000000000000000000000", Some(cost("0.0003")))]
#[case::fractional_exponent("1.0e-28", Some(Decimal::new(1, 28)))]
#[case::integer_exponent("10e-29", Some(Decimal::new(1, 28)))]
#[case::large_coefficient("100000000000000000000000000000e-29", Some(Decimal::ONE))]
#[case::positive_exponent("0.00000000000000000000000000001e+1", Some(Decimal::new(1, 28)))]
#[case::negative("-300.0E-6", Some(cost("-0.0003")))]
#[case::whole("20e+1", Some(cost("200")))]
#[case::zero("-0.00e-90", Some(Decimal::ZERO))]
#[case::outside_scale("1e-29", None)]
fn classifier_reply_exact_cost(#[case] number: &str, #[case] expected: Option<Decimal>) {
    let hidden = format!(r#""_hidden_params":{{"response_cost":{number}}}"#);
    let chat = json(&format!(r#"{{"choices":[{{"message":{{}}}}],{hidden}}}"#));
    let responses = json(&format!(r#"{{"output":[],{hidden}}}"#));
    let completion = chat_reply(AsyncAnswer::Response(Box::new(chat))).unwrap();
    let native_reply = responses_reply(GenericOutcome::Json(responses)).unwrap();
    assert_eq!(completion.cost, expected);
    assert_eq!(native_reply.cost, expected);
}

#[rstest]
#[tokio::test]
async fn classifier_timeout_class_answers_timeout(#[values(false, true)] native_leg: bool) {
    let router = Recording::new(Answer::Fail(timeout_class()));
    let call = classifier_call(native_leg.then(native), None);
    let error = ClassifierCompletion::complete(&classifier(&router), &call)
        .await
        .unwrap_err();
    assert!(matches!(error, ClassifierCallError::Timeout), "{error:?}");
}

#[rstest]
#[tokio::test]
async fn classifier_server_error_answers_failed(#[values(false, true)] native_leg: bool) {
    let router = Recording::new(Answer::Fail(ErrorClass::InternalServer(Box::new(context(
        "upstream failed",
    )))));
    let call = classifier_call(native_leg.then(native), None);
    let error = ClassifierCompletion::complete(&classifier(&router), &call)
        .await
        .unwrap_err();
    let ClassifierCallError::Failed { message } = error else {
        panic!("a server error is no timeout: {error:?}");
    };
    assert_eq!(message, "upstream failed");
}

#[rstest]
#[case::chat_without_choices(r#"{"id": "chatcmpl-1"}"#, false, "a chat completion")]
#[case::chat_with_a_list_content(
    r#"{"choices": [{"message": {"content": []}}]}"#,
    false,
    "a chat completion"
)]
#[case::responses_without_output(r#"{"id": "resp-1"}"#, true, "a Responses body")]
#[tokio::test]
async fn classifier_unreadable_answer_answers_failed(
    #[case] body: &'static str,
    #[case] native_leg: bool,
    #[case] shape: &str,
) {
    let router = Recording::new(Answer::Body(body));
    let call = classifier_call(native_leg.then(native), None);
    let error = ClassifierCompletion::complete(&classifier(&router), &call)
        .await
        .unwrap_err();
    let ClassifierCallError::Failed { message } = error else {
        panic!("an unreadable answer is no timeout: {error:?}");
    };
    assert_eq!(message, format!("the classifier answer is not {shape}"));
}

const SOLVER_FORMAT: &str = r#"{"json_schema":{"name":"llm_v2_forecast","schema":{"type":"object"},"strict":true},"type":"json_schema"}"#;
const DECISIONS_BODY: &str = r#"{"model":"jev-latest","answers":{"tier":{"type":"choice","choice":"SIMPLE","confidence":0.9,"probabilities":{"SIMPLE":0.9}}},"usage":{"input_tokens":3,"output_tokens":1},"_hidden_params":{"custom_llm_provider":"typesafe","response_cost":0.0004}}"#;
const DECISIONS_NO_COST: &str = r#"{"model":"jev-latest","answers":{"tier":{"type":"choice","choice":"SIMPLE","confidence":0.9,"probabilities":{"SIMPLE":0.9}}},"_hidden_params":{"custom_llm_provider":"typesafe"}}"#;
const DECISIONS_KEYS: [&str; 11] = [
    "model",
    "state",
    "questions",
    "timeout",
    "num_retries",
    "disable_fallbacks",
    "metadata",
    "proxy_server_request",
    "turn_off_message_logging",
    "litellm_session_id",
    "litellm_trace_id",
];

// a chat call sends acompletion max_tokens with the llm_v2 format, an encrypted one sends aresponses max_output_tokens
#[rstest]
#[case::chat(
    None,
    CHAT_BODY,
    ("acompletion", VERDICT),
    &["messages", "response_format", "max_tokens"],
    &[("max_tokens", "1024"), ("response_format", SOLVER_FORMAT), ("num_retries", "0"), ("disable_fallbacks", "true")]
)]
#[case::encrypted(
    Some(native()),
    RESPONSES_BODY,
    ("aresponses", "{\"tier\": \"COMPLEX\"}"),
    &["input", "instructions", "text", "store", "_require_encrypted_task_support", "reasoning", "max_output_tokens"],
    &[("max_output_tokens", "1024")]
)]
#[tokio::test]
async fn solver_dispatch_sends_the_llm_v2_output_limit(
    #[case] payload: Option<NativePayload>,
    #[case] body: &'static str,
    #[case] answered: (&str, &str),
    #[case] sent: &[&'static str],
    #[case] values: &[(&str, &str)],
) {
    let (expected_leg, content) = answered;
    let base = classifier_call(payload, None);
    let call = SolverCall {
        model: base.model,
        messages: base.messages,
        response_format: json(SOLVER_FORMAT),
        max_output_tokens: 1024,
        reasoning_effort: None,
        native: base.native,
        timeout: base.timeout,
        metadata: base.metadata,
        proxy_server_request: base.proxy_server_request,
        turn_off_message_logging: None,
        session: base.session,
    };
    let router = Recording::new(Answer::Body(body));
    let reply = SolverCompletion::complete(&classifier(&router), &call)
        .await
        .unwrap();
    assert_eq!(reply.content, content);
    let (leg, request) = router.only_call();
    assert_eq!(leg, expected_leg);
    assert_eq!(keys(&request), expected_keys(sent));
    let actual: Vec<(&str, String)> = values
        .iter()
        .map(|(key, _)| (*key, text(&request, key)))
        .collect();
    let expected: Vec<(&str, String)> = values
        .iter()
        .map(|(key, value)| (*key, (*value).to_owned()))
        .collect();
    assert_eq!(actual, expected);
}

struct DecisionsRecording {
    answer: Answer,
    calls: Mutex<Vec<RequestMap>>,
}

impl DecisionsRecording {
    fn new(answer: Answer) -> Arc<Self> {
        Arc::new(Self {
            answer,
            calls: Mutex::new(Vec::new()),
        })
    }

    fn calls(&self) -> Vec<RequestMap> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn only_call(&self) -> RequestMap {
        let calls = self.calls();
        assert_eq!(calls.len(), 1, "the Jev client calls adecisions once");
        calls[0].clone()
    }
}

#[async_trait]
impl DecisionsRouter for DecisionsRecording {
    async fn adecisions(&self, request: RequestMap) -> Result<GenericOutcome, GenericError> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request);
        match &self.answer {
            Answer::Body(body) => Ok(GenericOutcome::Json(json(body))),
            Answer::Fail(class) => Err(GenericError::from(class.clone())),
        }
    }
}

fn router_client(router: &Arc<DecisionsRecording>) -> JevClient {
    let shared: Arc<DecisionsRecording> = Arc::clone(router);
    JevClient::Router(RouterJevTransport { router: shared })
}

fn jev_dispatch() -> JevDispatch {
    let question = JevChoiceQuestion {
        kind: ChoiceType::Choice,
        instructions: "Pick a tier".to_owned(),
        criteria: IndexMap::from([("SIMPLE".to_owned(), "small tasks".to_owned())]),
    };
    JevDispatch {
        model: "jev-deployment".to_owned(),
        state: "hello".to_owned(),
        questions: IndexMap::from([("tier".to_owned(), question)]),
        timeout: Duration::from_millis(3000),
        metadata: kwargs(r#"{"internal_call_origin": "autorouter_classifier"}"#),
        proxy_server_request: json(
            r#"{"body": {"model": "jev-deployment"}, "originating_request_masked": null}"#,
        ),
        turn_off_message_logging: Some(false),
        session: kwargs(r#"{"litellm_session_id": "session-1", "litellm_trace_id": "trace-1"}"#),
    }
}

async fn decisions_answer(router: &Arc<DecisionsRecording>) -> Result<JevReply, JevTransportError> {
    router_client(router)
        .call(JevCall::Decisions(&jev_dispatch()))
        .await
}

#[tokio::test]
async fn jev_client_sends_litellm_adecisions_arguments() {
    let router = DecisionsRecording::new(Answer::Body(DECISIONS_BODY));
    let JevReply::Decisions(response) = decisions_answer(&router).await.unwrap() else {
        panic!("the router client answers a decisions reply");
    };
    let request = router.only_call();
    assert_eq!(keys(&request), DECISIONS_KEYS);
    assert_eq!(text(&request, "model"), r#""jev-deployment""#);
    assert_eq!(text(&request, "state"), r#""hello""#);
    assert_eq!(
        text(&request, "questions"),
        r#"{"tier":{"type":"choice","instructions":"Pick a tier","criteria":{"SIMPLE":"small tasks"}}}"#
    );
    assert_eq!(text(&request, "timeout"), "3.0");
    assert_eq!(text(&request, "num_retries"), "0");
    assert_eq!(text(&request, "disable_fallbacks"), "true");
    assert_eq!(
        text(&request, "metadata"),
        r#"{"internal_call_origin":"autorouter_classifier"}"#
    );
    assert_eq!(
        text(&request, "proxy_server_request"),
        r#"{"body":{"model":"jev-deployment"},"originating_request_masked":null}"#
    );
    assert_eq!(text(&request, "turn_off_message_logging"), "false");
    assert_eq!(text(&request, "litellm_session_id"), r#""session-1""#);
    assert_eq!(text(&request, "litellm_trace_id"), r#""trace-1""#);
    assert_eq!(
        serde_json::to_string(&response.hidden_params).unwrap(),
        r#"{"custom_llm_provider":"typesafe","response_cost":0.0004}"#
    );
    assert!(!response.extra.contains_key("_hidden_params"));
}

fn deployment_service(router: &Arc<DecisionsRecording>) -> JevClassifierService {
    let classifier = jev_section::Config {
        deployment_name: Some("jev-deployment".to_owned()),
        model: "jev-latest".to_owned(),
        api_key: None,
        api_base: None,
        timeout_ms: 3000,
        instructions: None,
        circuit_breaker_enabled: false,
        cooldown_seconds: 30.0,
    };
    let settings = Settings::resolve(&SettingsInputs {
        classifier: &classifier,
        tiers: &simple_tier(),
        classifier_fallback: ClassifierFallback::Heuristic,
        context: ContextSettings::default(),
        typesafe_api_key: None,
        typesafe_api_base: None,
    })
    .unwrap();
    JevClassifierService::new(
        settings,
        JevServiceDeps {
            transport: Arc::new(router_client(router)),
            scorer: Scorer::new(ScoringConfig::resolve(&scoring()).unwrap()).unwrap(),
            catalog: Arc::new(CatalogStore::default()),
            observer: None,
            clock: Arc::new(|| 0.0_f64),
        },
    )
}

fn simple_tier() -> TierSet {
    TierSet {
        definitions: None,
        pools: IndexMap::from([(
            "SIMPLE".to_owned(),
            TierPool::Single(TierModelEntry {
                model_name: "gpt-4o-mini".to_owned(),
                params: IndexMap::new(),
            }),
        )]),
        labels: BTreeMap::new(),
        non_reasoning: false,
        fallback: None,
    }
}

const fn scoring() -> scoring_section::Config {
    scoring_section::Config {
        tier_models: None,
        complexity_thresholds: None,
        dimension_weights: None,
        tier_boundaries: None,
        reasoning_override_min_score: None,
        code_keywords: None,
        reasoning_keywords: None,
        technical_keywords: None,
        custom_technical_keywords: None,
        simple_keywords: None,
        default_model: None,
    }
}

fn jev_request() -> ClassifierRequest<'static> {
    ClassifierRequest {
        prompt: "hello",
        system_prompt: None,
        request_kwargs: None,
        messages: &[],
        markers: &[],
        encrypted_task: None,
    }
}

#[tokio::test]
async fn jev_client_reply_cost_and_provider_reach_the_verdict() {
    let router = DecisionsRecording::new(Answer::Body(DECISIONS_BODY));
    let classified = deployment_service(&router)
        .classify(&jev_request())
        .await
        .unwrap();
    let verdict = classified.verdict.unwrap();
    assert_eq!(verdict.label, "SIMPLE");
    assert_eq!(verdict.cost, Some(cost("0.0004")));
    assert_eq!(verdict.provider, "typesafe");
    assert_eq!(text(&router.only_call(), "model"), r#""jev-deployment""#);
}

#[tokio::test]
async fn jev_client_without_response_cost_leaves_the_cost_unset() {
    let router = DecisionsRecording::new(Answer::Body(DECISIONS_NO_COST));
    let classified = deployment_service(&router)
        .classify(&jev_request())
        .await
        .unwrap();
    assert_eq!(classified.verdict.unwrap().cost, None);
}

#[tokio::test]
async fn jev_client_timeout_class_answers_timeout() {
    let router = DecisionsRecording::new(Answer::Fail(timeout_class()));
    let error = decisions_answer(&router).await.unwrap_err();
    assert!(matches!(error, JevTransportError::Timeout), "{error:?}");
}

#[tokio::test]
async fn jev_client_server_error_answers_failed() {
    let router = DecisionsRecording::new(Answer::Fail(ErrorClass::InternalServer(Box::new(
        context("upstream failed"),
    ))));
    let error = decisions_answer(&router).await.unwrap_err();
    let JevTransportError::Failed { message } = error else {
        panic!("a server error is no timeout: {error:?}");
    };
    assert_eq!(message, "upstream failed");
}

#[rstest]
#[case::openai_shape(r#"{"id":"dec-1","object":"decision","output":[]}"#)]
#[case::no_answers(r#"{"model":"jev-latest"}"#)]
#[tokio::test]
async fn jev_client_unreadable_answer_answers_failed(#[case] body: &'static str) {
    let router = DecisionsRecording::new(Answer::Body(body));
    let error = decisions_answer(&router).await.unwrap_err();
    let JevTransportError::Failed { message } = error else {
        panic!("an unreadable answer is no timeout: {error:?}");
    };
    assert!(message.contains("System One"), "{message}");
}

#[rstest]
#[case::text(r#"{"model":"jev-latest","answers":{},"_hidden_params":"cost"}"#)]
#[case::null(r#"{"model":"jev-latest","answers":{},"_hidden_params":null}"#)]
#[tokio::test]
async fn jev_client_non_object_hidden_params_read_as_empty(#[case] body: &'static str) {
    let router = DecisionsRecording::new(Answer::Body(body));
    let JevReply::Decisions(response) = decisions_answer(&router).await.unwrap() else {
        panic!("the router client answers a decisions reply");
    };
    assert!(response.hidden_params.is_empty());
    assert!(!response.extra.contains_key("_hidden_params"));
}

#[tokio::test]
async fn jev_client_router_refuses_an_http_call() {
    let router = DecisionsRecording::new(Answer::Body(DECISIONS_BODY));
    let transport = RouterJevTransport {
        router: Arc::<DecisionsRecording>::clone(&router),
    };
    let call = JevHttpCall {
        url: "https://typesafe.test/v1/systemone".to_owned(),
        authorization: SecretString::from("Bearer sk-direct"),
        request: JevSystemOneRequest {
            state: "hello".to_owned(),
            model: "jev-latest".to_owned(),
            questions: IndexMap::new(),
        },
        body: Vec::new(),
        timeout: Duration::from_millis(3000),
    };
    let answer = transport.call(JevCall::Http(&call)).await;
    assert!(matches!(answer, Err(JevTransportError::Unsupported { .. })));
    assert!(router.calls().is_empty());
}

fn proxied_client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

#[rstest]
#[case::deployment(Transport::Deployment { deployment_name: "jev-deployment".to_owned() }, 1)]
#[case::direct(
    Transport::Http { api_base: "https://typesafe.test".to_owned(), api_key: SecretString::from("sk-direct") },
    0
)]
#[tokio::test]
async fn jev_client_serves_the_branch_its_settings_chose(
    #[case] transport: Transport,
    #[case] routed: usize,
) {
    let router = DecisionsRecording::new(Answer::Body(DECISIONS_BODY));
    let shared: Arc<DecisionsRecording> = Arc::clone(&router);
    let client = JevClient::for_transport(&transport, shared, proxied_client());
    let answer = client.call(JevCall::Decisions(&jev_dispatch())).await;
    // the direct client refuses a decisions call, so only the routed branch reaches adecisions
    assert_eq!(usize::from(answer.is_ok()), routed);
    assert_eq!(router.calls().len(), routed);
}
