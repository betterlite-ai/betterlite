#![cfg(test)]

mod support;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use betterlite_config::sections::settings::JsonValue;
use betterlite_context::resource_config_selection::passthrough::PassthroughConfigTag;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::logging_success::types::SuccessResult;
use betterlite_models::decisions::Json;
use betterlite_openai::passthrough::transformation::types::PassthroughTarget;
use indexmap::IndexMap;
use tokio::sync::Mutex;

use self::support::{BedrockPort, Calls, success_log};
use super::super::config::PassthroughCallConfig;
use super::super::logging;
use super::super::success::{PassthroughLog, RelayLogging};
use super::super::{
    PassthroughBody, PassthroughCallArgs, PassthroughCallError, PassthroughRelay, PassthroughReply,
    allm_passthrough_route,
};
use super::support::{
    ENDPOINT, MODEL, base_args, bedrock_args, empty_environment, failing_aws, logging_log, object,
    ports, proxy_client, test_environment, vllm_args,
};
use crate::passthrough_stream::logging::SpendLogging as _;
use crate::passthrough_stream::spend_collection::{BoxedCollector, OwnedProviderSpend, SpendSink};

const EMBEDDINGS_BODY: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.5],"index":0}],"model":"text-embedding-3-small","usage":{"prompt_tokens":3,"total_tokens":3}}"#;
const GIGACHAT_BODY: &str = r#"{"id":"chat-1","created":17,"model":"GigaChat","choices":[{"index":0,"message":{"role":"assistant","content":"hey"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const NVIDIA_BODY: &str = r#"{"id":"cmpl-1","object":"chat.completion","created":7,"model":"meta/llama3-8b-instruct","choices":[]}"#;
const AZURE_AI_BODY: &str = r#"{"id":"doc-1","data":{"text":"hello"}}"#;
const TERMINAL: &str = r#"data: {"type":"response.completed","sequence_number":2,"response":{"id":"resp_1","created_at":7,"output":[],"status":"completed"}}"#;

fn args_for(model: &str) -> PassthroughCallArgs {
    let mut args = base_args();
    args.model = String::from(model);
    args.custom_llm_provider = None;
    args
}

async fn call_with(
    args: PassthroughCallArgs,
    environment: &BTreeMap<String, String>,
    log: &Arc<Mutex<PassthroughLog>>,
) -> Result<PassthroughReply, PassthroughCallError> {
    allm_passthrough_route(
        args,
        log,
        &proxy_client(1024),
        environment,
        &ports(failing_aws()),
    )
    .await
}

// the JSON the provider hook logged, read back the way the call converts a serde value
fn body_json(body: &str) -> Json {
    logging::json(&serde_json::from_str::<JsonValue>(body).expect("the fixture is JSON"))
}

// StandardPassThroughResponseObject(response=...) as B250's SuccessResult carries it
fn standard_body(body: &str) -> SuccessResult {
    let response = body_json(body);
    SuccessResult::Other(Json::Object(IndexMap::from([(
        String::from("response"),
        response,
    )])))
}

fn results(calls: &Calls) -> Vec<SuccessResult> {
    calls
        .results
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn responses(calls: &Calls) -> Vec<Json> {
    calls
        .responses
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

fn full_body(answer: PassthroughReply) -> Vec<u8> {
    let PassthroughBody::Full(bytes) = answer.body else {
        panic!("the upstream answered a full reply");
    };
    bytes.to_vec()
}

// a stream is logged only once the relay ends and its flush task has run
async fn drain_relay(relay: &mut PassthroughRelay) -> Vec<u8> {
    let mut body = Vec::new();
    while let Some(chunk) = relay.next_chunk().await.expect("the relay reads") {
        body.extend_from_slice(&chunk);
    }
    relay.background_tasks.close();
    relay.background_tasks.wait().await;
    body
}

fn responses_collector() -> BoxedCollector<SuccessResult> {
    let target = PassthroughTarget {
        model: "my-deployment",
        custom_llm_provider: "azure",
        endpoint: "responses",
    };
    let config = PassthroughCallConfig {
        tag: PassthroughConfigTag::Azure,
        environment: Arc::new(empty_environment()),
        ports: ports(failing_aws()),
        request_data: Arc::new(object(&[])),
    };
    let mut spend = OwnedProviderSpend::new(config, target);
    SpendSink::add(&mut spend, TERMINAL.as_bytes()).expect("the collector takes the chunk");
    spend.into_collector()
}

fn relay_logging(log: &Arc<Mutex<PassthroughLog>>) -> RelayLogging {
    RelayLogging {
        log: Arc::clone(log),
        model: String::from("my-deployment"),
        custom_llm_provider: String::from("azure"),
        endpoint: String::from("responses"),
    }
}

#[tokio::test]
async fn azure_embeddings_full_reply_logs_the_embedding_response() {
    let serving = serve(reply("200 fixture", &[], EMBEDDINGS_BODY), Duration::ZERO).unwrap();
    let base = format!("http://{}", serving.address);
    let environment = test_environment(&[
        ("AZURE_API_BASE", base.as_str()),
        ("AZURE_API_KEY", "azure-env-key"),
    ]);
    let mut args = args_for("azure/my-deployment");
    args.endpoint = String::from("/embeddings");
    args.extra.insert(
        "api_version".to_owned(),
        JsonValue::String(String::from("2024-02-01")),
    );
    let (log, calls) = success_log();
    let answer = call_with(args, &environment, &log)
        .await
        .expect("the upstream answers");
    assert_eq!(answer.status, 200);
    let expected = body_json(EMBEDDINGS_BODY);
    assert_eq!(
        results(&calls),
        vec![SuccessResult::Embeddings(expected.clone())]
    );
    assert_eq!(responses(&calls), vec![expected]);
    let logged = log.lock().await;
    assert_eq!(logged.state.call_type, "aembedding");
    assert_eq!(
        logged.state.model_call_details.get("log_event_type"),
        Some(&Json::Text(String::from("successful_api_call")))
    );
}

#[tokio::test]
async fn azure_ai_full_reply_logs_the_standard_pass_through_object() {
    let serving = serve(reply("200 fixture", &[], AZURE_AI_BODY), Duration::ZERO).unwrap();
    let base = format!("http://{}", serving.address);
    let environment = test_environment(&[
        ("AZURE_AI_API_BASE", base.as_str()),
        ("AZURE_AI_API_KEY", "azure-ai-key"),
        ("AZURE_AD_TOKEN", "azure-ai-ad-token"),
    ]);
    let mut args = args_for("azure_ai/my-deployment");
    args.endpoint = String::from("ocr");
    let (log, calls) = success_log();
    let answer = call_with(args, &environment, &log)
        .await
        .expect("the upstream answers");
    assert_eq!(answer.status, 200);
    let expected = standard_body(AZURE_AI_BODY);
    assert_eq!(results(&calls), vec![expected]);
}

// the Azure chat completion OpenAIGPTConfig.transform_response decodes
const AZURE_CHAT_BODY: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":7,"model":"my-deployment","choices":[{"index":0,"message":{"role":"assistant","content":"hey"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const AZURE_CHAT_STREAM: &str = concat!(
    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"my-deployment\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"He\"}}]}\n\n",
    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"my-deployment\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"y\"},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n",
);

fn usage_number(fields: &IndexMap<String, Json>, key: &str) -> Option<i64> {
    let Some(Json::Object(usage)) = fields.get("usage") else {
        return None;
    };
    let Some(Json::Number(number)) = usage.get(key) else {
        return None;
    };
    number.as_i64()
}

struct ChoiceView {
    content: Option<String>,
    finish_reason: Option<String>,
}

fn first_choice_view(fields: &IndexMap<String, Json>) -> ChoiceView {
    let mut view = ChoiceView {
        content: None,
        finish_reason: None,
    };
    let Some(Json::List(choices)) = fields.get("choices") else {
        return view;
    };
    let Some(Json::Object(choice)) = choices.first() else {
        return view;
    };
    if let Some(Json::Text(reason)) = choice.get("finish_reason") {
        view.finish_reason = Some(reason.clone());
    }
    if let Some(Json::Object(message)) = choice.get("message")
        && let Some(Json::Text(content)) = message.get("content")
    {
        view.content = Some(content.clone());
    }
    view
}

// The body LiteLLM dumps for a collected stream: the record's fields, its hidden params under the private key.
const STREAMED_BODY_KEYS: [&str; 9] = [
    "_hidden_params",
    "choices",
    "created",
    "id",
    "model",
    "object",
    "service_tier",
    "system_fingerprint",
    "usage",
];

fn assert_streamed_body_keys(fields: &IndexMap<String, Json>) {
    let mut keys: Vec<&str> = fields.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, STREAMED_BODY_KEYS);
}

// The Azure chat call both reply tests send, with the api-version query its endpoint needs.
fn azure_chat_call(base: &str) -> (PassthroughCallArgs, BTreeMap<String, String>) {
    let environment =
        test_environment(&[("AZURE_API_BASE", base), ("AZURE_API_KEY", "azure-env-key")]);
    let mut args = args_for("azure/my-deployment");
    args.endpoint = String::from("/chat/completions");
    args.extra.insert(
        "api_version".to_owned(),
        JsonValue::String(String::from("2024-02-01")),
    );
    (args, environment)
}

// The stream request whose relayed user message the assembled stream counts prompt tokens from.
fn azure_chat_stream_body() -> JsonValue {
    let messages = JsonValue::Array(vec![JsonValue::Object(object(&[
        ("role", JsonValue::String(String::from("user"))),
        ("content", JsonValue::String(String::from("Hello"))),
    ]))]);
    JsonValue::Object(object(&[
        ("messages", messages),
        ("stream", JsonValue::Bool(true)),
    ]))
}

#[tokio::test]
async fn azure_chat_full_reply_logs_the_chat_response() {
    let serving = serve(reply("200 fixture", &[], AZURE_CHAT_BODY), Duration::ZERO).unwrap();
    let (args, environment) = azure_chat_call(&format!("http://{}", serving.address));
    let (log, calls) = success_log();
    let answer = call_with(args, &environment, &log)
        .await
        .expect("the upstream answers");
    assert_eq!(answer.status, 200);
    let recorded = results(&calls);
    assert_eq!(recorded.len(), 1);
    let SuccessResult::Chat(Json::Object(fields)) = &recorded[0] else {
        panic!("the Azure chat reply is logged as Chat");
    };
    assert_eq!(
        fields.get("id"),
        Some(&Json::Text(String::from("chatcmpl-1")))
    );
    assert_eq!(
        fields.get("object"),
        Some(&Json::Text(String::from("chat.completion")))
    );
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(String::from("my-deployment")))
    );
    let view = first_choice_view(fields);
    assert_eq!(view.content.as_deref(), Some("hey"));
    assert_eq!(view.finish_reason.as_deref(), Some("stop"));
    assert_eq!(usage_number(fields, "prompt_tokens"), Some(3));
    assert_eq!(usage_number(fields, "completion_tokens"), Some(2));
    assert_eq!(usage_number(fields, "total_tokens"), Some(5));
    assert_eq!(responses(&calls), vec![recorded[0].response().clone()]);
    assert_eq!(log.lock().await.state.call_type, "passthrough");
}

#[tokio::test]
async fn azure_chat_stream_logs_the_assembled_chat_response() {
    let serving = serve(reply("200 fixture", &[], AZURE_CHAT_STREAM), Duration::ZERO).unwrap();
    let (mut args, environment) = azure_chat_call(&format!("http://{}", serving.address));
    args.json = Some(azure_chat_stream_body());
    let (log, calls) = success_log();
    let answer = call_with(args, &environment, &log)
        .await
        .expect("the stream starts");
    assert_eq!(answer.status, 200);
    let PassthroughBody::Stream(mut relay) = answer.body else {
        panic!("expected a stream");
    };
    assert_eq!(
        drain_relay(&mut relay).await,
        AZURE_CHAT_STREAM.as_bytes().to_vec()
    );
    let recorded = results(&calls);
    assert_eq!(recorded.len(), 1);
    let SuccessResult::Chat(Json::Object(fields)) = &recorded[0] else {
        panic!("the assembled stream is logged as Chat");
    };
    assert_streamed_body_keys(fields);
    assert_eq!(
        fields.get("id"),
        Some(&Json::Text(String::from("chatcmpl-1")))
    );
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(String::from("my-deployment")))
    );
    let view = first_choice_view(fields);
    assert_eq!(view.content.as_deref(), Some("Hey"));
    assert_eq!(view.finish_reason.as_deref(), Some("stop"));
    // The relayed message counts through the request body LiteLLM's model_call_details carries.
    assert_eq!(usage_number(fields, "prompt_tokens"), Some(8));
    assert_eq!(usage_number(fields, "completion_tokens"), Some(1));
    assert_eq!(usage_number(fields, "total_tokens"), Some(9));
    assert!(responses(&calls).is_empty());
    assert_eq!(log.lock().await.state.call_type, "passthrough");
}

#[tokio::test]
async fn gigachat_chat_full_reply_logs_the_chat_response() {
    let serving = serve(reply("200 fixture", &[], GIGACHAT_BODY), Duration::ZERO).unwrap();
    let base = format!("http://{}/api/v1", serving.address);
    let environment = test_environment(&[
        ("GIGACHAT_API_BASE", base.as_str()),
        ("GIGACHAT_ACCESS_TOKEN", "env-token"),
    ]);
    let (log, calls) = success_log();
    let answer = call_with(args_for("gigachat/GigaChat"), &environment, &log)
        .await
        .expect("the upstream answers");
    assert_eq!(answer.status, 200);
    let recorded = results(&calls);
    assert_eq!(recorded.len(), 1);
    let SuccessResult::Chat(Json::Object(fields)) = &recorded[0] else {
        panic!("the GigaChat reply is logged as Chat");
    };
    assert_eq!(fields.get("id"), Some(&Json::Text(String::from("chat-1"))));
    assert_eq!(
        fields.get("object"),
        Some(&Json::Text(String::from("chat.completion")))
    );
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(String::from("GigaChat")))
    );
    assert_eq!(responses(&calls), vec![recorded[0].response().clone()]);
    let logged = log.lock().await;
    assert_eq!(
        logged.state.model_call_details.get("end_time"),
        Some(&Json::Text(String::from("2024-01-01T00:00:02+00:00")))
    );
    assert_eq!(
        logged.state.model_call_details.get("log_event_type"),
        Some(&Json::Text(String::from("successful_api_call")))
    );
}

// The translated chunks GigaChat's parse loop assembles, with the usage the last one reports.
const GIGACHAT_STREAM: &str = concat!(
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"one\"}}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"two\"}}]}\n\n",
    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
);

#[tokio::test]
async fn gigachat_stream_logs_the_assembled_chat_response() {
    let serving = serve(reply("200 fixture", &[], GIGACHAT_STREAM), Duration::ZERO).unwrap();
    let base = format!("http://{}/api/v1", serving.address);
    let environment = test_environment(&[
        ("GIGACHAT_API_BASE", base.as_str()),
        ("GIGACHAT_ACCESS_TOKEN", "env-token"),
    ]);
    let mut args = args_for("gigachat/GigaChat");
    args.json = Some(JsonValue::Object(object(&[(
        "stream",
        JsonValue::Bool(true),
    )])));
    let (log, calls) = success_log();
    let answer = call_with(args, &environment, &log)
        .await
        .expect("the stream starts");
    assert_eq!(answer.status, 200);
    let PassthroughBody::Stream(mut relay) = answer.body else {
        panic!("expected a stream");
    };
    assert_eq!(
        drain_relay(&mut relay).await,
        GIGACHAT_STREAM.as_bytes().to_vec()
    );
    let recorded = results(&calls);
    assert_eq!(recorded.len(), 1);
    let SuccessResult::Chat(Json::Object(fields)) = &recorded[0] else {
        panic!("the assembled stream is logged as Chat");
    };
    assert_streamed_body_keys(fields);
    let view = first_choice_view(fields);
    assert_eq!(view.content.as_deref(), Some("onetwo"));
    assert_eq!(view.finish_reason.as_deref(), Some("stop"));
    assert_eq!(usage_number(fields, "prompt_tokens"), Some(3));
    assert_eq!(usage_number(fields, "completion_tokens"), Some(2));
    assert_eq!(usage_number(fields, "total_tokens"), Some(5));
    assert!(responses(&calls).is_empty());
    assert_eq!(log.lock().await.state.call_type, "passthrough");
}

#[tokio::test]
async fn nvidia_full_reply_logs_the_standard_pass_through_object() {
    let serving = serve(reply("200 fixture", &[], NVIDIA_BODY), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1", serving.address);
    let environment = test_environment(&[
        ("NVIDIA_NIM_API_BASE", base.as_str()),
        ("NVIDIA_NIM_API_KEY", "nim-env-key"),
    ]);
    let (log, calls) = success_log();
    let answer = call_with(
        args_for("nvidia_nim/meta/llama3-8b-instruct"),
        &environment,
        &log,
    )
    .await
    .expect("the upstream answers");
    assert_eq!(answer.status, 200);
    let expected = standard_body(NVIDIA_BODY);
    assert_eq!(results(&calls), vec![expected.clone()]);
    assert_eq!(responses(&calls), vec![expected.response().clone()]);
}

#[tokio::test]
async fn vllm_full_reply_logs_an_unrecognized_result() {
    let serving = serve(reply("200 fixture", &[], "pong"), Duration::ZERO).unwrap();
    let (log, calls) = success_log();
    let answer = call_with(
        vllm_args(&format!("http://{}/v1", serving.address)),
        &empty_environment(),
        &log,
    )
    .await
    .expect("the upstream answers");
    assert_eq!(answer.status, 200);
    assert_eq!(results(&calls), vec![SuccessResult::Other(Json::Null)]);
    assert!(responses(&calls).is_empty());
}

#[tokio::test]
async fn a_redirect_reply_logs_the_unrecognized_result() {
    let serving = serve(reply("302 fixture", &[], "moved"), Duration::ZERO).unwrap();
    let (log, calls) = success_log();
    let answer = call_with(
        vllm_args(&format!("http://{}/v1", serving.address)),
        &empty_environment(),
        &log,
    )
    .await
    .expect("a redirect is an answer");
    assert_eq!(answer.status, 302);
    assert_eq!(full_body(answer), b"moved".to_vec());
    assert_eq!(results(&calls), vec![SuccessResult::Other(Json::Null)]);
}

#[tokio::test]
async fn an_upstream_400_logs_nothing() {
    let serving = serve(reply("400 fixture", &[], "bad request"), Duration::ZERO).unwrap();
    let (log, calls) = success_log();
    let error = call_with(
        vllm_args(&format!("http://{}/v1", serving.address)),
        &empty_environment(),
        &log,
    )
    .await
    .err()
    .expect("400 is an error");
    let PassthroughCallError::UpstreamStatus { status, .. } = error else {
        panic!("expected the upstream status");
    };
    assert_eq!(status, 400);
    assert!(results(&calls).is_empty());
    assert_eq!(
        log.lock()
            .await
            .state
            .model_call_details
            .get("log_event_type"),
        Some(&Json::Text(String::from("pre_api_call")))
    );
}

#[tokio::test]
async fn a_call_without_a_success_handler_logs_nothing() {
    let serving = serve(reply("200 fixture", &[], "pong"), Duration::ZERO).unwrap();
    let log = logging_log();
    let answer = call_with(
        vllm_args(&format!("http://{}/v1", serving.address)),
        &empty_environment(),
        &log,
    )
    .await
    .expect("the upstream answers");
    assert_eq!(answer.status, 200);
    assert_eq!(full_body(answer), b"pong".to_vec());
    let logged = log.lock().await;
    assert_eq!(logged.state.call_type, "passthrough");
    assert_eq!(
        logged.state.model_call_details.get("log_event_type"),
        Some(&Json::Text(String::from("pre_api_call")))
    );
}

#[tokio::test]
async fn an_azure_responses_stream_logs_its_terminal_event_once() {
    let body = format!("{TERMINAL}\n\n");
    let serving = serve(reply("200 fixture", &[], &body), Duration::ZERO).unwrap();
    let base = format!("http://{}", serving.address);
    let environment = test_environment(&[
        ("AZURE_API_BASE", base.as_str()),
        ("AZURE_API_KEY", "azure-env-key"),
    ]);
    let mut args = args_for("azure/my-deployment");
    args.endpoint = String::from("/responses");
    args.extra.insert(
        "api_version".to_owned(),
        JsonValue::String(String::from("2024-02-01")),
    );
    args.json = Some(JsonValue::Object(object(&[(
        "stream",
        JsonValue::Bool(true),
    )])));
    let (log, calls) = success_log();
    let answer = call_with(args, &environment, &log)
        .await
        .expect("the stream starts");
    assert_eq!(answer.status, 200);
    let PassthroughBody::Stream(mut relay) = answer.body else {
        panic!("expected a stream");
    };
    assert_eq!(drain_relay(&mut relay).await, body.as_bytes().to_vec());
    let recorded = results(&calls);
    assert_eq!(recorded.len(), 1);
    let SuccessResult::Other(Json::Object(fields)) = &recorded[0] else {
        panic!("the terminal event is logged as an object");
    };
    assert_eq!(
        fields.get("type"),
        Some(&Json::Text(String::from("response.completed")))
    );
    assert!(responses(&calls).is_empty());
    assert_eq!(log.lock().await.state.call_type, "aresponses");
}

#[tokio::test]
async fn the_relay_reports_the_calls_target() {
    let serving = serve(reply("200 fixture", &[], "data: one\n\n"), Duration::ZERO).unwrap();
    let mut args = vllm_args(&format!("http://{}/v1", serving.address));
    args.json = Some(JsonValue::Object(object(&[(
        "stream",
        JsonValue::Bool(true),
    )])));
    let log = logging_log();
    let answer = allm_passthrough_route(
        args,
        &log,
        &proxy_client(1024),
        &empty_environment(),
        &ports(failing_aws()),
    )
    .await
    .expect("the stream starts");
    let PassthroughBody::Stream(mut relay) = answer.body else {
        panic!("expected a stream");
    };
    let target = relay.logging.spend_target();
    assert_eq!(target.model, MODEL);
    assert_eq!(target.custom_llm_provider, "vllm");
    assert_eq!(target.endpoint, ENDPOINT);
    assert_eq!(drain_relay(&mut relay).await, b"data: one\n\n".to_vec());
}

#[tokio::test]
async fn a_bedrock_reply_logs_the_port_answer_as_chat() {
    let serving = serve(reply("200 fixture", &[], "pong"), Duration::ZERO).unwrap();
    let base = format!("http://{}", serving.address);
    let port = Arc::new(BedrockPort {
        base: base.clone(),
        collected: Arc::new(StdMutex::new(Vec::new())),
    });
    let (log, calls) = success_log();
    let answer = allm_passthrough_route(
        bedrock_args(&base),
        &log,
        &proxy_client(1024),
        &empty_environment(),
        &ports(port),
    )
    .await
    .expect("the upstream answers");
    assert_eq!(answer.status, 200);
    let recorded = results(&calls);
    assert_eq!(recorded.len(), 1);
    let SuccessResult::Chat(Json::Object(fields)) = &recorded[0] else {
        panic!("the Bedrock reply is logged as Chat");
    };
    assert_eq!(
        fields.get("id"),
        Some(&Json::Text(String::from("port-logged")))
    );
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(String::from("anthropic.claude")))
    );
    assert_eq!(responses(&calls), vec![recorded[0].response().clone()]);
    let logged = log.lock().await;
    assert_eq!(
        logged.state.model_call_details.get("port_invoked"),
        Some(&Json::Bool(true))
    );
}

#[tokio::test]
async fn a_bedrock_stream_flushes_the_port_collector_answer() {
    let serving = serve(reply("200 fixture", &[], "data: one\n\n"), Duration::ZERO).unwrap();
    let base = format!("http://{}", serving.address);
    let port = Arc::new(BedrockPort {
        base: base.clone(),
        collected: Arc::new(StdMutex::new(Vec::new())),
    });
    let mut args = bedrock_args(&base);
    args.endpoint = String::from("invoke-with-response-stream");
    let (log, calls) = success_log();
    let answer = allm_passthrough_route(
        args,
        &log,
        &proxy_client(1024),
        &empty_environment(),
        &ports(Arc::clone(&port)),
    )
    .await
    .expect("the stream starts");
    assert_eq!(answer.status, 200);
    let PassthroughBody::Stream(mut relay) = answer.body else {
        panic!("expected a stream");
    };
    assert_eq!(drain_relay(&mut relay).await, b"data: one\n\n".to_vec());
    assert_eq!(port.streamed_bytes(), b"data: one\n\n".to_vec());
    let recorded = results(&calls);
    assert_eq!(recorded.len(), 1);
    let SuccessResult::Chat(Json::Object(fields)) = &recorded[0] else {
        panic!("the collected stream is logged as Chat");
    };
    assert_eq!(
        fields.get("id"),
        Some(&Json::Text(String::from("port-stream")))
    );
    assert_eq!(
        fields.get("model"),
        Some(&Json::Text(String::from("anthropic.claude")))
    );
    assert_eq!(log.lock().await.state.call_type, "passthrough");
}

#[test]
fn the_sync_flush_logs_the_collected_stream() {
    let (log, calls) = success_log();
    let logging = relay_logging(&log);
    logging
        .flush_collected_chunks(responses_collector())
        .expect("the flush logs");
    let recorded = results(&calls);
    assert_eq!(recorded.len(), 1);
    let SuccessResult::Other(Json::Object(fields)) = &recorded[0] else {
        panic!("the terminal event is logged as an object");
    };
    assert_eq!(
        fields.get("type"),
        Some(&Json::Text(String::from("response.completed")))
    );
    assert_eq!(log.blocking_lock().state.call_type, "aresponses");
}

#[test]
fn the_sync_flush_without_a_handler_logs_nothing() {
    let log = logging_log();
    let logging = relay_logging(&log);
    logging
        .flush_collected_chunks(responses_collector())
        .expect("no handler is not an error");
    assert!(
        log.blocking_lock()
            .state
            .model_call_details
            .get("log_event_type")
            .is_none()
    );
}
