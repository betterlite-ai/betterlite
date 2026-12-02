#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::embedding::{EmbeddingRequest, EmbeddingVector};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::{Json, Object};
use futures_util::StreamExt as _;
use http::HeaderMap;
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use url::Url;

use crate::azure_dispatch::call::Composition;
use crate::operation::{
    ChatCompletion, ChatOperation, EmbeddingOperation, OperationError, OperationRequest,
    OperationResult,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedHttp, PreparedRequest, Upstream};
use crate::provider::Provider;
use crate::self_hosted_dispatch::SelfHosted;
use crate::self_hosted_dispatch::runtime::SelfHostedRuntime;
use crate::vllm::completion::ENGINE_ERROR;

use super::{SharedCall, TEXT_COMPLETION_ROUTE};

const NO_SETTINGS: &str = "model_list: []\n";
const LITELLM_BASE: &str = "litellm_settings:\n  api_base: http://litellm:9000/v1\n";
const LITELLM_KEY: &str = "litellm_settings:\n  api_key: litellm-key\n";

const CHAT_REPLY: &str = r#"{"id":"chatcmpl-1","object":"chat.completion","created":7,"model":"vllm-up","choices":[{"index":0,"message":{"role":"assistant","content":"hi"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;

const EMBEDDING_REPLY: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.1,0.2],"index":0}],"model":"vllm-up","usage":{"prompt_tokens":3,"completion_tokens":0,"total_tokens":3}}"#;

const OOBABOOGA_EMBEDDING_REPLY: &str = r#"{"data":[{"embedding":[0.1,0.2]}]}"#;

const CHAT_STREAM: &str = "data: {\"id\":\"c\",\"object\":\"chat.completion.chunk\",\"created\":7,\"model\":\"vllm-up\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata: [DONE]\n\n";

fn environment_map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

// the one runtime a deployment carries, built over the test's own environment map
fn server_runtime(source: &str, environment: &[(&str, &str)]) -> Arc<SelfHostedRuntime> {
    let variables = environment_map(environment);
    let config = ConfigLoader {
        lookup: variables.clone(),
    }
    .load(source)
    .expect("the config");
    Arc::new(SelfHostedRuntime::new(&config, variables).expect("the runtime"))
}

fn deployment(
    api_base: &str,
    api_key: Option<&str>,
    runtime: Option<&Arc<SelfHostedRuntime>>,
) -> Deployment {
    Deployment {
        model: String::from("up-model"),
        api_base: api_base.to_owned(),
        endpoint: Url::parse("http://placeholder/v1/chat/completions").expect("the endpoint"),
        api_key: api_key.map(SecretString::from),
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        provider_affinity_header: None,
        anthropic: None,
        regional: None,
        self_hosted: runtime.map(Arc::clone),
        model_id: Some(String::from("dep-1")),
    }
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn client() -> ProxiedClient {
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("the policy");
    ProxiedClient::outbound(&Arc::new(policy)).expect("the client")
}

fn chat(request_model: Option<&str>, streamed: bool) -> OperationRequest {
    let mut request = ChatRequest::parse(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"temperature":0.25}"#,
    )
    .expect("the chat request");
    request.model = request_model.map(str::to_owned);
    let operation = ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    };
    if streamed {
        return OperationRequest::Stream(Box::new(operation));
    }
    OperationRequest::Chat(Box::new(operation))
}

// a streamed chat operation over a request the test writes, for the stream usage policy's cases
fn streamed_chat(source: &[u8]) -> OperationRequest {
    let request = ChatRequest::parse(source).expect("the chat request");
    OperationRequest::Stream(Box::new(ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    }))
}

// the text route's bridge marker, named before the provider call the bridge sends
fn mark_text_route(request: &mut OperationRequest) {
    let OperationRequest::Stream(operation) = request else {
        panic!("only a stream reaches the text route");
    };
    operation.request.passthrough.insert(
        String::from(TEXT_COMPLETION_ROUTE),
        serde_json::Value::Bool(true),
    );
}

fn embedding() -> OperationRequest {
    let request = EmbeddingRequest::parse(br#"{"model":"emb","input":"hello"}"#)
        .expect("the embedding request");
    OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("emb"),
        request,
    }))
}

fn http_of(prepared: &PreparedRequest) -> &PreparedHttp {
    let (PreparedRequest::Chat(chat)
    | PreparedRequest::Stream(chat)
    | PreparedRequest::Embedding(chat)) = prepared
    else {
        panic!("the self-hosted adapter prepares an HTTP request");
    };
    &chat.http
}

fn body_of(prepared: &PreparedRequest) -> Object {
    let Json::Object(body) =
        serde_json::from_slice(&http_of(prepared).body).expect("the request body")
    else {
        panic!("the request body is an object");
    };
    body
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    let value = headers.get(name)?;
    let text = value.to_str().ok()?;
    Some(text.to_owned())
}

fn assert_unavailable(error: &OperationError, slug: &str) {
    let OperationError::UnavailableAdapter { provider } = error else {
        panic!("the member answers UnavailableAdapter, got {error}");
    };
    assert_eq!(provider, slug);
}

fn assert_message(body: &Object) {
    let Some(Json::List(messages)) = body.get("messages") else {
        panic!("the body lists its messages: {body:?}");
    };
    assert_eq!(messages.len(), 1);
    let Json::Object(message) = &messages[0] else {
        panic!("the message is an object: {messages:?}");
    };
    assert_eq!(message.get("role"), Some(&Json::Text(String::from("user"))));
    assert_eq!(
        message.get("content"),
        Some(&Json::Text(String::from("hi")))
    );
}

fn assert_temperature(body: &Object) {
    let expected = Number::from_f64(0.25_f64).expect("the temperature");
    assert_eq!(body.get("temperature"), Some(&Json::Number(expected)));
}

#[rstest]
#[case::hosted_vllm("hosted_vllm", SelfHosted::HostedVllm)]
#[case::vllm("vllm", SelfHosted::Vllm)]
#[case::oobabooga("oobabooga", SelfHosted::Oobabooga)]
#[case::lemonade("lemonade", SelfHosted::Lemonade)]
#[case::docker_model_runner("docker_model_runner", SelfHosted::DockerModelRunner)]
#[case::llamafile("llamafile", SelfHosted::Llamafile)]
#[case::lm_studio("lm_studio", SelfHosted::LmStudio)]
#[case::xinference("xinference", SelfHosted::Xinference)]
#[case::ollama("ollama", SelfHosted::Ollama)]
#[case::ollama_chat("ollama_chat", SelfHosted::OllamaChat)]
#[case::triton("triton", SelfHosted::Triton)]
#[case::petals("petals", SelfHosted::Petals)]
fn self_hosted_slugs(#[case] slug: &str, #[case] member: SelfHosted) {
    let composition = Arc::new(Composition::default());
    let provider = Provider::from_slug(slug, &composition).expect("a self-hosted slug");
    assert_eq!(provider, Provider::SelfHosted(member));
    assert_eq!(member.slug(), slug);
}

// The four native servers B10234 builds answer the slug's 501 until their arms exist.
#[rstest]
#[case::ollama(SelfHosted::Ollama)]
#[case::ollama_chat(SelfHosted::OllamaChat)]
#[case::triton(SelfHosted::Triton)]
#[case::petals(SelfHosted::Petals)]
fn native_members_wait(#[case] member: SelfHosted) {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000", Some("sk-key"), Some(&runtime));
    let chat_error = Provider::SelfHosted(member)
        .prepare(&chat(None, false), &built, &catalog())
        .expect_err("the native member waits");
    assert_unavailable(&chat_error, member.slug());
    let embedding_error = Provider::SelfHosted(member)
        .prepare(&embedding(), &built, &catalog())
        .expect_err("the native member waits");
    assert_unavailable(&embedding_error, member.slug());
}

// Every built member sends through the server's one runtime; a deployment without it keeps the slug's 501.
#[rstest]
#[case::hosted_vllm(SelfHosted::HostedVllm)]
#[case::lm_studio(SelfHosted::LmStudio)]
#[case::lemonade(SelfHosted::Lemonade)]
fn no_runtime(#[case] member: SelfHosted) {
    let unprepared = deployment("http://host:8000", Some("sk-key"), None);
    let error = Provider::SelfHosted(member)
        .prepare(&chat(None, false), &unprepared, &catalog())
        .expect_err("a deployment without a runtime");
    assert_unavailable(&error, member.slug());
}

// One credentials case: what the startup resolution stores and the key and base the arm then sends.
struct CredentialCase<'case> {
    member: SelfHosted,
    api_base: &'case str,
    api_key: Option<&'case str>,
    source: &'case str,
    environment: &'case [(&'case str, &'case str)],
    url: &'case str,
    authorization: Option<&'case str>,
}

// The key and base each member sends, resolved from the values the startup resolution would store.
#[rstest]
#[case::own_key(CredentialCase {
    member: SelfHosted::HostedVllm,
    api_base: "http://host:8000",
    api_key: Some("own-key"),
    source: NO_SETTINGS,
    environment: &[],
    url: "http://host:8000/chat/completions",
    authorization: Some("Bearer own-key"),
})]
#[case::own_base(CredentialCase {
    member: SelfHosted::HostedVllm,
    api_base: "http://host:8000",
    api_key: None,
    source: NO_SETTINGS,
    environment: &[("HOSTED_VLLM_API_KEY", "env-key")],
    url: "http://host:8000/chat/completions",
    authorization: Some("Bearer env-key"),
})]
#[case::litellm_base(CredentialCase {
    member: SelfHosted::HostedVllm,
    api_base: "",
    api_key: None,
    source: LITELLM_BASE,
    environment: &[],
    url: "http://litellm:9000/v1/chat/completions",
    authorization: None,
})]
#[case::lemonade_sentinel(CredentialCase {
    member: SelfHosted::Lemonade,
    api_base: "http://host:8000",
    api_key: Some("lemonade"),
    source: NO_SETTINGS,
    environment: &[],
    url: "http://host:8000/chat/completions",
    authorization: Some("Bearer lemonade"),
})]
#[case::xinference_litellm_key(CredentialCase {
    member: SelfHosted::Xinference,
    api_base: "http://host:8000",
    api_key: None,
    source: LITELLM_KEY,
    environment: &[],
    url: "http://host:8000/chat/completions",
    authorization: Some("Bearer litellm-key"),
})]
#[case::carried_values_only(CredentialCase {
    member: SelfHosted::LmStudio,
    api_base: "http://host:8000",
    api_key: None,
    source: NO_SETTINGS,
    environment: &[
        ("LM_STUDIO_API_KEY", "env-key"),
        ("LM_STUDIO_API_BASE", "http://env:1234"),
    ],
    url: "http://host:8000/chat/completions",
    authorization: None,
})]
fn credentials(#[case] case: CredentialCase<'_>) {
    let runtime = server_runtime(case.source, case.environment);
    let built = deployment(case.api_base, case.api_key, Some(&runtime));
    let prepared = Provider::SelfHosted(case.member)
        .prepare(&chat(None, false), &built, &catalog())
        .expect("the prepared call");
    let http = http_of(&prepared);
    assert_eq!(http.url.as_str(), case.url);
    assert_eq!(
        header(&http.headers, "authorization").as_deref(),
        case.authorization
    );
}

// One chat request case: the values the startup resolution stores and the request the arm builds from them.
struct ChatCase<'case> {
    member: SelfHosted,
    streamed: bool,
    api_base: &'case str,
    api_key: Option<&'case str>,
    url: &'case str,
    authorization: Option<&'case str>,
}

// Each member's URL, Authorization header and body, over the base and key the startup resolution stores.
#[rstest]
#[case::hosted_vllm(ChatCase {
    member: SelfHosted::HostedVllm,
    streamed: false,
    api_base: "http://host:8000/v1",
    api_key: Some("sk-own"),
    url: "http://host:8000/v1/chat/completions",
    authorization: Some("Bearer sk-own"),
})]
#[case::hosted_vllm_stream(ChatCase {
    member: SelfHosted::HostedVllm,
    streamed: true,
    api_base: "http://host:8000/v1",
    api_key: Some("sk-own"),
    url: "http://host:8000/v1/chat/completions",
    authorization: Some("Bearer sk-own"),
})]
#[case::lemonade(ChatCase {
    member: SelfHosted::Lemonade,
    streamed: false,
    api_base: "http://host:8000",
    api_key: Some("lemonade"),
    url: "http://host:8000/chat/completions",
    authorization: Some("Bearer lemonade"),
})]
#[case::lm_studio(ChatCase {
    member: SelfHosted::LmStudio,
    streamed: false,
    api_base: "http://host:1234/v1",
    api_key: Some("sk-lm"),
    url: "http://host:1234/v1/chat/completions",
    authorization: Some("Bearer sk-lm"),
})]
#[case::llamafile(ChatCase {
    member: SelfHosted::Llamafile,
    streamed: false,
    api_base: "http://host:8080/v1",
    api_key: Some("sk-file"),
    url: "http://host:8080/v1/chat/completions",
    authorization: Some("Bearer sk-file"),
})]
#[case::docker_model_runner(ChatCase {
    member: SelfHosted::DockerModelRunner,
    streamed: false,
    api_base: "http://host:22088/engines/llama.cpp",
    api_key: Some("dummy-key"),
    url: "http://host:22088/engines/llama.cpp/v1/chat/completions",
    authorization: Some("Bearer dummy-key"),
})]
#[case::xinference(ChatCase {
    member: SelfHosted::Xinference,
    streamed: false,
    api_base: "http://host:9997/v1",
    api_key: Some("sk-x"),
    url: "http://host:9997/v1/chat/completions",
    authorization: Some("Bearer sk-x"),
})]
#[case::oobabooga(ChatCase {
    member: SelfHosted::Oobabooga,
    streamed: false,
    api_base: "http://host:5000",
    api_key: Some("sk-dropped"),
    url: "http://host:5000/v1/chat/completions",
    authorization: None,
})]
fn chat_requests(#[case] case: ChatCase<'_>) {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment(case.api_base, case.api_key, Some(&runtime));
    let request = if case.streamed {
        chat(Some("g"), true)
    } else {
        chat(Some("g"), false)
    };
    let prepared = Provider::SelfHosted(case.member)
        .prepare(&request, &built, &catalog())
        .expect("the prepared call");
    let http = http_of(&prepared);
    assert_eq!(http.url.as_str(), case.url);
    assert_eq!(
        header(&http.headers, "authorization").as_deref(),
        case.authorization
    );
    if case.streamed {
        assert_eq!(
            header(&http.headers, "accept").as_deref(),
            Some("text/event-stream")
        );
    }
    let body = body_of(&prepared);
    assert_eq!(
        body.get("model"),
        Some(&Json::Text(String::from("up-model")))
    );
    assert_message(&body);
    assert_temperature(&body);
    if case.streamed {
        let Some(Json::Object(options)) = body.get("stream_options") else {
            panic!("the chat stream asks the member for usage: {body:?}");
        };
        assert_eq!(options.get("include_usage"), Some(&Json::Bool(true)));
        assert_eq!(options.len(), 1);
    } else {
        assert!(body.get("stream_options").is_none(), "{body:?}");
    }
}

// atext_completion never adds stream usage, so a /v1/completions stream keeps whatever its caller chose.
#[test]
fn a_text_route_stream_keeps_the_callers_stream_usage_choice() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let provider = Provider::SelfHosted(SelfHosted::HostedVllm);
    let mut chosen = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#,
    );
    mark_text_route(&mut chosen);
    let prepared = provider
        .prepare(&chosen, &built, &catalog())
        .expect("the prepared text stream");
    let body = body_of(&prepared);
    let Some(Json::Object(options)) = body.get("stream_options") else {
        panic!("the caller's stream options stay: {body:?}");
    };
    assert_eq!(options.get("include_usage"), Some(&Json::Bool(false)));
    assert_eq!(options.len(), 1);
    let mut absent = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
    );
    mark_text_route(&mut absent);
    let prepared = provider
        .prepare(&absent, &built, &catalog())
        .expect("the prepared text stream");
    let body = body_of(&prepared);
    assert!(body.get("stream_options").is_none(), "{body:?}");
}

// general_settings.always_include_stream_usage false turns the proxy's own usage request off.
#[test]
fn always_include_stream_usage_off_keeps_a_chat_stream_quiet() {
    let runtime = server_runtime(
        "general_settings:\n  always_include_stream_usage: false\n",
        &[],
    );
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let prepared = Provider::SelfHosted(SelfHosted::HostedVllm)
        .prepare(&chat(None, true), &built, &catalog())
        .expect("the prepared stream");
    let body = body_of(&prepared);
    assert!(body.get("stream_options").is_none(), "{body:?}");
}

// always_include_stream_usage true asks every stream for usage, even on the text route, but keeps an explicit false.
#[test]
fn always_include_stream_usage_on_asks_every_stream() {
    let runtime = server_runtime(
        "general_settings:\n  always_include_stream_usage: true\n",
        &[],
    );
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let provider = Provider::SelfHosted(SelfHosted::HostedVllm);
    let prepared = provider
        .prepare(&chat(None, true), &built, &catalog())
        .expect("the prepared chat stream");
    let body = body_of(&prepared);
    let Some(Json::Object(options)) = body.get("stream_options") else {
        panic!("the chat stream asks for usage: {body:?}");
    };
    assert_eq!(options.get("include_usage"), Some(&Json::Bool(true)));
    let mut absent = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true}"#,
    );
    mark_text_route(&mut absent);
    let prepared = provider
        .prepare(&absent, &built, &catalog())
        .expect("the prepared text stream");
    let body = body_of(&prepared);
    let Some(Json::Object(options)) = body.get("stream_options") else {
        panic!("the text stream asks for usage too: {body:?}");
    };
    assert_eq!(options.get("include_usage"), Some(&Json::Bool(true)));
    let chosen = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"stream_options":{"include_usage":false}}"#,
    );
    let prepared = provider
        .prepare(&chosen, &built, &catalog())
        .expect("the prepared chosen stream");
    let body = body_of(&prepared);
    let Some(Json::Object(options)) = body.get("stream_options") else {
        panic!("the caller's options stay: {body:?}");
    };
    assert_eq!(options.get("include_usage"), Some(&Json::Bool(false)));
}

// get_optional_params applies the deployment's additional_drop_params to the options the proxy added.
#[test]
fn a_deployment_drop_removes_the_injected_stream_options() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let mut built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    built.additional_drop_params = vec![String::from("stream_options")];
    let prepared = Provider::SelfHosted(SelfHosted::HostedVllm)
        .prepare(&chat(None, true), &built, &catalog())
        .expect("the prepared stream");
    let body = body_of(&prepared);
    assert!(body.get("stream_options").is_none(), "{body:?}");
}

// the call's own additional_drop_params drops the injected options the same way.
#[test]
fn a_request_drop_removes_the_injected_stream_options() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let request = streamed_chat(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"stream":true,"additional_drop_params":["stream_options"]}"#,
    );
    let prepared = Provider::SelfHosted(SelfHosted::HostedVllm)
        .prepare(&request, &built, &catalog())
        .expect("the prepared stream");
    let body = body_of(&prepared);
    assert!(body.get("stream_options").is_none(), "{body:?}");
    assert!(!body.contains_key("additional_drop_params"), "{body:?}");
}

#[rstest]
#[case::hosted_vllm(SelfHosted::HostedVllm, false)]
#[case::lemonade(SelfHosted::Lemonade, false)]
#[case::oobabooga(SelfHosted::Oobabooga, false)]
#[case::hosted_vllm_stream(SelfHosted::HostedVllm, true)]
#[tokio::test]
async fn chat_replies(#[case] member: SelfHosted, #[case] streamed: bool) {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    if streamed {
        streamed_reply(member, &runtime).await;
    } else {
        buffered_reply(member, &runtime);
    }
}

// A streamed member answers LiteLLM's frames over the route's shared stream path.
async fn streamed_reply(member: SelfHosted, runtime: &Arc<SelfHostedRuntime>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let mut serving = JoinSet::new();
    serving.spawn(serve_reply(listener, "text/event-stream", CHAT_STREAM));
    let built = deployment(&base, Some("sk-reply"), Some(runtime));
    let prepared = Provider::SelfHosted(member)
        .prepare(&chat(Some("g"), true), &built, &catalog())
        .expect("the prepared stream");
    let provider = Provider::SelfHosted(member);
    let client = client();
    let upstream = provider
        .execute(&client, &prepared, &built)
        .await
        .expect("the streamed answer");
    let decoded = provider
        .decode(&prepared, upstream)
        .expect("the decoded stream");
    let OperationResult::Stream(stream) = decoded else {
        panic!("a chat stream decodes as a stream");
    };
    let mut frames = stream.body_stream();
    let mut seen = Vec::new();
    while let Some(frame) = frames.next().await {
        seen.extend(frame.expect("a stream frame"));
    }
    let text = String::from_utf8(seen).expect("the stream text");
    assert!(text.contains("data: [DONE]"), "{text}");
    let request = serving
        .join_next()
        .await
        .expect("the serving task")
        .expect("the served request");
    assert!(request.starts_with("POST /chat/completions "), "{request}");
    let accept = request.to_lowercase();
    assert!(accept.contains("accept: text/event-stream"), "{request}");
}

// A buffered member answers the proxy's own completion, with the model LiteLLM leaves on it.
fn buffered_reply(member: SelfHosted, runtime: &Arc<SelfHostedRuntime>) {
    let built = deployment("http://host:8000", Some("sk-reply"), Some(runtime));
    let prepared = Provider::SelfHosted(member)
        .prepare(&chat(None, false), &built, &catalog())
        .expect("the prepared call");
    let upstream = Upstream::Buffered(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: CHAT_REPLY.as_bytes().to_vec(),
    });
    let decoded = Provider::SelfHosted(member)
        .decode(&prepared, upstream)
        .expect("the decoded reply");
    let OperationResult::Chat(completion) = decoded else {
        panic!("a buffered reply decodes as a chat completion");
    };
    let ChatCompletion::OpenAi(response) = completion else {
        panic!("the self-hosted members answer the OpenAI completion");
    };
    assert_eq!(response.choices[0].message.content.as_deref(), Some("hi"));
    assert_eq!(
        serde_json::to_string(&response.choices[0].message.provider_specific_fields)
            .expect("the provider fields write as JSON"),
        r#"{"refusal":null}"#
    );
    let expected = match member {
        SelfHosted::Lemonade => String::from("lemonade/up-model"),
        SelfHosted::HostedVllm => String::from("vllm-up"),
        SelfHosted::Oobabooga => String::from("up-model"),
        SelfHosted::Vllm
        | SelfHosted::DockerModelRunner
        | SelfHosted::Llamafile
        | SelfHosted::LmStudio
        | SelfHosted::Xinference
        | SelfHosted::Ollama
        | SelfHosted::OllamaChat
        | SelfHosted::Triton
        | SelfHosted::Petals => panic!("{member:?} has no case in this test"),
    };
    assert_eq!(response.model, expected);
}

// One embedding request case: the values the startup resolution stores and the body the arm builds.
struct EmbeddingCase<'case> {
    member: SelfHosted,
    api_base: &'case str,
    api_key: Option<&'case str>,
    environment: &'case [(&'case str, &'case str)],
    url: &'case str,
    authorization: Option<&'case str>,
    names_model: bool,
}

#[rstest]
#[case::hosted_vllm(EmbeddingCase {
    member: SelfHosted::HostedVllm,
    api_base: "http://host:8000/v1",
    api_key: Some("sk-emb"),
    environment: &[],
    url: "http://host:8000/v1/embeddings",
    authorization: Some("Bearer sk-emb"),
    names_model: true,
})]
#[case::xinference(EmbeddingCase {
    member: SelfHosted::Xinference,
    api_base: "",
    api_key: None,
    environment: &[("XINFERENCE_API_BASE", "http://xinference:9997/v1")],
    url: "http://xinference:9997/v1/embeddings",
    authorization: Some("Bearer stub-xinference-key"),
    names_model: true,
})]
#[case::oobabooga(EmbeddingCase {
    member: SelfHosted::Oobabooga,
    api_base: "http://host:5000",
    api_key: Some("sk-o"),
    environment: &[],
    url: "http://host:5000/v1/embeddings",
    authorization: Some("Token sk-o"),
    names_model: false,
})]
fn embedding_requests(#[case] case: EmbeddingCase<'_>) {
    let runtime = server_runtime(NO_SETTINGS, case.environment);
    let built = deployment(case.api_base, case.api_key, Some(&runtime));
    let prepared = Provider::SelfHosted(case.member)
        .prepare(&embedding(), &built, &catalog())
        .expect("the prepared embedding");
    let http = http_of(&prepared);
    assert_eq!(http.url.as_str(), case.url);
    assert_eq!(
        header(&http.headers, "authorization").as_deref(),
        case.authorization
    );
    let body = body_of(&prepared);
    assert!(body.get("input").is_some(), "{body:?}");
    let model = body.get("model");
    if case.names_model {
        assert_eq!(model, Some(&Json::Text(String::from("up-model"))));
    } else {
        assert_eq!(model, None, "{body:?}");
    }
}

#[rstest]
#[case::hosted_vllm(SelfHosted::HostedVllm, "http://host:8000/v1", Some("sk-emb"), &[], EMBEDDING_REPLY)]
#[case::xinference(
    SelfHosted::Xinference,
    "",
    None,
    &[("XINFERENCE_API_BASE", "http://xinference:9997/v1")],
    EMBEDDING_REPLY
)]
#[case::oobabooga(
    SelfHosted::Oobabooga,
    "http://host:5000",
    Some("sk-o"),
    &[],
    OOBABOOGA_EMBEDDING_REPLY
)]
fn embedding_replies(
    #[case] member: SelfHosted,
    #[case] api_base: &str,
    #[case] api_key: Option<&str>,
    #[case] environment: &[(&str, &str)],
    #[case] reply: &str,
) {
    let runtime = server_runtime(NO_SETTINGS, environment);
    let built = deployment(api_base, api_key, Some(&runtime));
    let prepared = Provider::SelfHosted(member)
        .prepare(&embedding(), &built, &catalog())
        .expect("the prepared embedding");
    let upstream = Upstream::Buffered(UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: reply.as_bytes().to_vec(),
    });
    let decoded = Provider::SelfHosted(member)
        .decode(&prepared, upstream)
        .expect("the decoded embedding");
    let OperationResult::Embedding(response) = decoded else {
        panic!("an embedding reply decodes as an embedding");
    };
    assert_eq!(response.model, "emb");
    let expected = EmbeddingVector::Floats(vec![
        Number::from_f64(0.1_f64).expect("a number"),
        Number::from_f64(0.2_f64).expect("a number"),
    ]);
    assert_eq!(response.data[0].embedding, expected);
}

// The shared openai_like arm: the ready call is sent, logged and decoded over the deployment's own base and key.
#[rstest]
#[case::llamafile(SelfHosted::Llamafile)]
#[case::lm_studio(SelfHosted::LmStudio)]
#[tokio::test]
async fn embedding_shared(#[case] member: SelfHosted) {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("the listener");
    let base = format!("http://{}", listener.local_addr().expect("the address"));
    let built = deployment(&base, Some("sk-shared"), Some(&runtime));
    let prepared = Provider::SelfHosted(member)
        .prepare(&embedding(), &built, &catalog())
        .expect("the prepared embedding");
    assert!(matches!(prepared, PreparedRequest::SelfHosted(_)));
    let mut serving = JoinSet::new();
    serving.spawn(serve_reply(listener, "application/json", EMBEDDING_REPLY));
    let client = client();
    let upstream = Provider::SelfHosted(member)
        .execute(&client, &prepared, &built)
        .await
        .expect("the embedding answer");
    let decoded = Provider::SelfHosted(member)
        .decode(&prepared, upstream)
        .expect("the decoded embedding");
    let request = serving
        .join_next()
        .await
        .expect("the serving task")
        .expect("the served request");
    assert_shared_request(&request);
    let OperationResult::Embedding(response) = decoded else {
        panic!("an embedding reply decodes as an embedding");
    };
    let expected = EmbeddingVector::Floats(vec![
        Number::from_f64(0.1_f64).expect("a number"),
        Number::from_f64(0.2_f64).expect("a number"),
    ]);
    assert_eq!(response.data[0].embedding, expected);
}

fn assert_shared_request(request: &str) {
    let lowered = request.to_lowercase();
    assert!(request.starts_with("POST /embeddings "), "{request}");
    assert!(
        lowered.contains("authorization: bearer sk-shared"),
        "{request}"
    );
    assert!(request.contains(r#""model":"up-model""#), "{request}");
    assert!(request.contains(r#""input":"hello""#), "{request}");
}

#[derive(Clone, Copy)]
enum Refusal {
    VllmEngine,
    MissingBase,
    OobaboogaStream,
    LemonadeEmbedding,
}

#[rstest]
#[case::vllm_engine(Refusal::VllmEngine)]
#[case::missing_base(Refusal::MissingBase)]
#[case::oobabooga_stream(Refusal::OobaboogaStream)]
#[case::lemonade_embedding(Refusal::LemonadeEmbedding)]
fn refusals(#[case] refusal: Refusal) {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    match refusal {
        Refusal::VllmEngine => vllm_engine(&runtime),
        Refusal::MissingBase => missing_base(&runtime),
        Refusal::OobaboogaStream => oobabooga_stream(&runtime),
        Refusal::LemonadeEmbedding => lemonade_embedding(&runtime),
    }
}

fn vllm_engine(runtime: &Arc<SelfHostedRuntime>) {
    let built = deployment("http://host:8000", Some("sk-key"), Some(runtime));
    let error = Provider::SelfHosted(SelfHosted::Vllm)
        .prepare(&chat(None, false), &built, &catalog())
        .expect_err("the engine cannot run");
    let (status, message) = provider_error(&error);
    assert_eq!(status, ENGINE_ERROR.status().unwrap_or_default());
    assert_eq!(message, ENGINE_ERROR.to_string());
}

fn missing_base(runtime: &Arc<SelfHostedRuntime>) {
    let built = deployment("", None, Some(runtime));
    let error = Provider::SelfHosted(SelfHosted::HostedVllm)
        .prepare(&chat(None, false), &built, &catalog())
        .expect_err("no base builds no request");
    let (status, message) = provider_error(&error);
    assert_eq!(status, 400);
    assert_eq!(
        message,
        "api_base is required for hosted_vllm. Please pass `api_base`"
    );
}

fn oobabooga_stream(runtime: &Arc<SelfHostedRuntime>) {
    let built = deployment("http://host:5000", Some("sk-key"), Some(runtime));
    let error = Provider::SelfHosted(SelfHosted::Oobabooga)
        .prepare(&chat(None, true), &built, &catalog())
        .expect_err("the raw stream waits for another task");
    assert_unavailable(&error, "oobabooga");
}

fn lemonade_embedding(runtime: &Arc<SelfHostedRuntime>) {
    let built = deployment("http://host:8000", Some("lemonade"), Some(runtime));
    let error = Provider::SelfHosted(SelfHosted::Lemonade)
        .prepare(&embedding(), &built, &catalog())
        .expect_err("lemonade has no embedding arm");
    let OperationError::UnsupportedOperation {
        provider,
        operation,
    } = error
    else {
        panic!("lemonade refuses embeddings with UnsupportedOperation");
    };
    assert_eq!(provider, "lemonade");
    assert_eq!(operation, "embedding");
}

// The runtime's Debug names the struct and keeps the configured key out of it.
#[test]
fn runtime_debug_hides_its_settings() {
    let runtime = server_runtime(LITELLM_KEY, &[]);
    let text = format!("{runtime:?}");
    assert!(text.starts_with("SelfHostedRuntime"), "{text}");
    assert!(!text.contains("litellm-key"), "{text}");
}

// hosted_vllm embeddings keep the four names get_optional_params_embeddings advertises.
#[test]
fn embedding_requests_carry_the_advertised_optional_params() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-emb"), Some(&runtime));
    let request = EmbeddingRequest::parse(
        br#"{"model":"emb","input":"hello","user":"u","dimensions":2,"encoding_format":"base64"}"#,
    )
    .expect("the embedding request");
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("emb"),
        request,
    }));
    let prepared = Provider::SelfHosted(SelfHosted::HostedVllm)
        .prepare(&operation, &built, &catalog())
        .expect("the prepared embedding");
    let body = body_of(&prepared);
    assert_eq!(body.get("user"), Some(&Json::Text(String::from("u"))));
    assert_eq!(
        body.get("dimensions"),
        Some(&Json::Number(Number::from(2_u32)))
    );
    assert_eq!(
        body.get("encoding_format"),
        Some(&Json::Text(String::from("base64")))
    );
}

// An OpenAI-compatible member keeps the embedding names get_optional_params_embeddings passes through.
#[test]
fn xinference_embedding_carries_the_openai_embedding_params() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:9997/v1", Some("sk-x"), Some(&runtime));
    let request =
        EmbeddingRequest::parse(br#"{"model":"emb","input":"hello","user":"u","dimensions":2}"#)
            .expect("the embedding request");
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("emb"),
        request,
    }));
    let prepared = Provider::SelfHosted(SelfHosted::Xinference)
        .prepare(&operation, &built, &catalog())
        .expect("the prepared embedding");
    let body = body_of(&prepared);
    assert_eq!(body.get("user"), Some(&Json::Text(String::from("u"))));
    assert_eq!(
        body.get("dimensions"),
        Some(&Json::Number(Number::from(2_u32)))
    );
}

// hosted_vllm's map turns an enabled thinking budget into the reasoning_effort the body carries.
#[test]
fn hosted_vllm_chat_maps_thinking_to_reasoning_effort() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-own"), Some(&runtime));
    let request = ChatRequest::parse(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"thinking":{"type":"enabled","budget_tokens":4096}}"#,
    )
    .expect("the chat request");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    }));
    let prepared = Provider::SelfHosted(SelfHosted::HostedVllm)
        .prepare(&operation, &built, &catalog())
        .expect("the prepared call");
    let body = body_of(&prepared);
    assert_eq!(
        body.get("reasoning_effort"),
        Some(&Json::Text(String::from("high")))
    );
    assert!(!body.contains_key("thinking"), "{body:?}");
}

// The member's map drops a name it does not know; get_optional_params restores an explicitly allowed one after it.
#[test]
fn allowed_openai_params_survive_the_member_map() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:1234/v1", Some("sk-lm"), Some(&runtime));
    let request = ChatRequest::parse(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"reasoning_effort":"high","allowed_openai_params":["reasoning_effort"]}"#,
    )
    .expect("the chat request");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    }));
    let prepared = Provider::SelfHosted(SelfHosted::LmStudio)
        .prepare(&operation, &built, &catalog())
        .expect("the prepared call");
    let body = body_of(&prepared);
    assert_eq!(
        body.get("reasoning_effort"),
        Some(&Json::Text(String::from("high")))
    );
}

// A provider name the member's map does not know reaches it at the top level, as the OpenAI client merges extra_body.
#[test]
fn provider_fields_land_at_the_top_level() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:1234/v1", Some("sk-lm"), Some(&runtime));
    let request = ChatRequest::parse(
        br#"{"model":"g","messages":[{"role":"user","content":"hi"}],"top_k":5}"#,
    )
    .expect("the chat request");
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("up-model"),
        request,
        control: ControlOptions::default(),
    }));
    let prepared = Provider::SelfHosted(SelfHosted::LmStudio)
        .prepare(&operation, &built, &catalog())
        .expect("the prepared call");
    let body = body_of(&prepared);
    assert_eq!(body.get("top_k"), Some(&Json::Number(Number::from(5_u32))));
    assert!(!body.contains_key("extra_body"), "{body:?}");
}

// The request's own drop controls reach get_optional_params_embeddings, so a name they drop never fails the call.
#[rstest]
#[case::drop_params(br#"{"model":"emb","input":"hello","dimensions":2,"drop_params":true}"#)]
#[case::additional_drop_params(
    br#"{"model":"emb","input":"hello","dimensions":2,"additional_drop_params":["dimensions"]}"#
)]
fn embedding_drop_controls_follow_the_request(#[case] raw: &[u8]) {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:1234/v1", Some("sk-lm"), Some(&runtime));
    let request = EmbeddingRequest::parse(raw).expect("the embedding request");
    let operation = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("emb"),
        request,
    }));
    let prepared = Provider::SelfHosted(SelfHosted::LmStudio)
        .prepare(&operation, &built, &catalog())
        .expect("the dropped dimensions still prepare");
    let PreparedRequest::SelfHosted(inner) = &prepared else {
        panic!("lm_studio prepares the shared embedding call");
    };
    let SharedCall { call, .. } = &inner.0;
    assert!(
        call.optional_params.is_empty(),
        "{:?}",
        call.optional_params
    );
}

// A prepared request derives Debug, so its credential header prints the name and hides the key.
#[test]
fn prepared_debug_hides_the_key() {
    let runtime = server_runtime(NO_SETTINGS, &[]);
    let built = deployment("http://host:8000/v1", Some("sk-secret"), Some(&runtime));
    let provider = Provider::SelfHosted(SelfHosted::HostedVllm);
    let chat_prepared = provider
        .prepare(&chat(None, false), &built, &catalog())
        .expect("the prepared call");
    let chat_text = format!("{chat_prepared:?}");
    assert!(!chat_text.contains("sk-secret"), "{chat_text}");
    assert!(chat_text.contains("Sensitive"), "{chat_text}");
    let embedding_prepared = provider
        .prepare(&embedding(), &built, &catalog())
        .expect("the prepared embedding");
    let embedding_text = format!("{embedding_prepared:?}");
    assert!(!embedding_text.contains("sk-secret"), "{embedding_text}");
    assert!(embedding_text.contains("Sensitive"), "{embedding_text}");
}

fn provider_error(error: &OperationError) -> (u16, String) {
    let OperationError::Provider { response } = error else {
        panic!("the arm raises a provider error, got {error}");
    };
    let message = String::from_utf8(response.body.clone()).expect("the error text");
    (response.status, message)
}

async fn read_wire_request(socket: &mut TcpStream) -> String {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(socket.read_u8().await.expect("the request head"));
    }
    let text = String::from_utf8(head).expect("the request head text");
    let length: usize = text
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .expect("the content length")
        .parse()
        .expect("a numeric length");
    let mut body = vec![0_u8; length];
    socket
        .read_exact(&mut body)
        .await
        .expect("the request body");
    format!(
        "{text}{}",
        String::from_utf8(body).expect("the request body text")
    )
}

async fn serve_reply(listener: TcpListener, content_type: &str, reply: &str) -> String {
    let (mut socket, _) = listener.accept().await.expect("the connection");
    let request = read_wire_request(&mut socket).await;
    let head = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        reply.len()
    );
    socket
        .write_all(format!("{head}{reply}").as_bytes())
        .await
        .expect("the reply");
    socket.shutdown().await.expect("the close");
    request
}
