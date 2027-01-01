use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;
use std::{io, str};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::stream::Lease;
use betterlite_http::proxy::{ProxiedClient, StreamResponse, UpstreamResponse};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::edenai_common::{MISSING_KEY_MESSAGE, RESPONSE_COST_HEADER};
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::{CatalogCapabilities, Object};
use betterlite_openai::stream::{SseError, SseParser};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use futures_util::{StreamExt as _, TryStreamExt as _, stream};
use http::{HeaderMap, Method};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tokio::sync::Mutex;
use tokio::task::JoinSet;

use crate::azure_dispatch::call::Composition;
use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::gateway_provider_dispatch::adapter::stream::with_cost;
use crate::operation::{
    ChatOperation, EmbeddingOperation, OperationError, OperationRequest, OperationResult,
};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Provider;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;

fn deployment() -> Deployment {
    let params = IndexMap::from([
        (
            "model".to_owned(),
            JsonValue::Text("openai/seller".to_owned()),
        ),
        (
            "api_key".to_owned(),
            JsonValue::Text("seller-key".to_owned()),
        ),
        (
            "api_base".to_owned(),
            JsonValue::Text("https://mock/v3/".to_owned()),
        ),
    ]);
    Deployment::from_params(params).unwrap()
}

fn adapter() -> Provider {
    let provider = Provider::from_slug("edenai", &Arc::new(Composition::default())).unwrap();
    assert_eq!(provider.name(), "edenai");
    provider
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn chat(stream: bool) -> OperationRequest {
    let mut request = ChatRequest::parse(
        br#"{"model":"public","messages":[{"role":"user","content":"hi"}],"temperature":1}"#,
    )
    .unwrap();
    request.stream = stream;
    let operation = Box::new(ChatOperation {
        model: "openai/seller".to_owned(),
        request,
        control: ControlOptions::default(),
    });
    if stream {
        OperationRequest::Stream(operation)
    } else {
        OperationRequest::Chat(operation)
    }
}

#[test]
fn gateway_sends_seller_chat_to_the_eden_base() {
    let prepared = adapter()
        .prepare(&chat(false), &deployment(), &catalog())
        .unwrap();
    let PreparedRequest::Chat(call) = prepared else {
        panic!("expected chat")
    };
    assert_eq!(call.http.method, Method::POST);
    assert_eq!(call.http.url.as_str(), "https://mock/v3/chat/completions");
    assert_eq!(call.http.headers["authorization"], "Bearer seller-key");
    assert!(call.http.headers["authorization"].is_sensitive());
    let body: Object = serde_json::from_slice(&call.http.body).unwrap();
    assert_eq!(body["model"], "openai/seller");
    assert_eq!(body["messages"][0]["content"], "hi");
    assert_eq!(body["temperature"], 1_i32);
    assert!(!body.contains_key("stream_options"));
}

#[test]
fn gateway_eden_stream_requests_usage() {
    let prepared = adapter()
        .prepare(&chat(true), &deployment(), &catalog())
        .unwrap();
    let PreparedRequest::Stream(call) = prepared else {
        panic!("expected stream")
    };
    let body: Object = serde_json::from_slice(&call.http.body).unwrap();
    assert_eq!(body["stream"].as_bool(), Some(true));
    assert_eq!(
        body["stream_options"]["include_usage"].as_bool(),
        Some(true)
    );
}

#[rstest]
#[case::configured(false, false, "Bearer configured")]
#[case::configured_stream(true, false, "Bearer configured")]
#[case::resolved(false, true, "Bearer seller-key")]
fn eden_chat_authorization(#[case] stream: bool, #[case] keyed: bool, #[case] expected: &str) {
    let mut target = deployment();
    if !keyed {
        target.api_key = None;
    }
    let mut runtime = eden_runtime(&eden_client());
    Arc::get_mut(&mut runtime).unwrap().keys.headers = Some(BTreeMap::from([(
        "authorization".to_owned(),
        "Bearer configured".to_owned(),
    )]));
    target.regional = Some(runtime);
    let (PreparedRequest::Chat(call) | PreparedRequest::Stream(call)) = adapter()
        .prepare(&chat(stream), &target, &catalog())
        .unwrap()
    else {
        panic!("expected chat preparation")
    };
    assert_eq!(call.http.headers["authorization"], expected);
    assert_eq!(call.http.headers.get_all("authorization").iter().count(), 1);
}

#[test]
fn eden_chat_rejects_an_invalid_base() {
    let mut row = deployment();
    "http://[".clone_into(&mut row.api_base);
    let error = adapter()
        .prepare(&chat(false), &row, &catalog())
        .unwrap_err();
    let OperationError::Encode { source } = error else {
        panic!("expected a URL encoding error")
    };
    assert!(source.to_string().contains("invalid IPv6 address"));
}

fn eden_embedding() -> OperationRequest {
    let request = EmbeddingRequest::parse(
        br#"{"model":"public","input":"hello","dimensions":2,"headers":{"x-test":"old","x-original":"kept"},
              "extra_headers":{"x-test":"caller","x-extra":"new"}}"#,
    )
    .unwrap();
    OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: "openai/seller".to_owned(),
        request,
    }))
}

#[rstest]
#[case::count((0_i32..1_024_i32).map(|id| format!(r#""x-header-{id}":"value""#)).collect::<Vec<_>>().join(","))]
#[case::bytes(format!(r#""long":"{}""#, "a".repeat(0x0000_F000)))]
fn eden_embedding_rejects_headers(#[case] supplied: String) {
    let mut operation = eden_embedding();
    let OperationRequest::Embedding(call) = &mut operation else {
        panic!("expected embedding request");
    };
    call.request.passthrough.insert(
        "headers".to_owned(),
        serde_json::from_str(&format!("{{{supplied}}}")).unwrap(),
    );
    let Err(OperationError::Provider { response }) =
        adapter().prepare(&operation, &deployment(), &catalog())
    else {
        panic!("expected a client error");
    };
    assert_eq!(response.status, 400);
}

#[test]
fn gateway_sends_and_decodes_eden_embeddings() {
    let provider = adapter();
    let prepared = provider
        .prepare(&eden_embedding(), &deployment(), &catalog())
        .unwrap();
    let PreparedRequest::Embedding(call) = &prepared else {
        panic!("expected embedding")
    };
    assert_eq!(call.http.method, Method::POST);
    assert_eq!(call.http.url.as_str(), "https://mock/v3/embeddings");
    assert_eq!(call.http.headers["authorization"], "Bearer seller-key");
    assert!(call.http.headers["authorization"].is_sensitive());
    assert_eq!(call.http.headers["x-test"], "caller");
    assert_eq!(call.http.headers["x-extra"], "new");
    assert_eq!(call.http.headers["x-original"], "kept");
    let body: Object = serde_json::from_slice(&call.http.body).unwrap();
    assert!(!body.contains_key("headers"));
    assert_eq!(body["model"], "openai/seller");
    assert_eq!(body["input"], "hello");
    assert_eq!(body["dimensions"], 2_i32);
    let response = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{
          "data":[{"index":0,"object":"embedding","embedding":[1,2]}],
          "model":"openai/seller","usage":{"total_tokens":2}
        }"#
        .to_vec(),
    };
    let OperationResult::Embedding(answer) = provider
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap()
    else {
        panic!("expected embedding answer")
    };
    assert_eq!(answer.model, "public");
    assert_eq!(answer.usage.total_tokens, 2);
    assert_eq!(answer.data.len(), 1);
}

#[test]
fn eden_embedding_keeps_provider_error_status_and_text() {
    let provider = adapter();
    let prepared = provider
        .prepare(&eden_embedding(), &deployment(), &catalog())
        .unwrap();
    let upstream = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{"error":{"code":429,"message":"slow down"}}"#.to_vec(),
    };
    let Err(OperationError::Provider { response }) =
        provider.decode(&prepared, Upstream::Buffered(upstream))
    else {
        panic!("expected an Eden embedding error")
    };
    assert_eq!(response.status, 429_u16);
    assert!(
        str::from_utf8(&response.body)
            .unwrap()
            .contains("slow down")
    );
}

#[rstest]
#[case::configured(false, "https://mock/v3/chat/completions", "Bearer seller-key")]
#[case::live(true, "https://configured/v3/chat/completions", "Bearer live-key")]
#[tokio::test]
async fn eden_chat_resolves_live_credentials(
    #[case] use_live: bool,
    #[case] endpoint: &str,
    #[case] authorization: &str,
) {
    let mut row = deployment();
    row.regional = Some(eden_runtime(&eden_client()));
    if use_live {
        row.api_base.clear();
        row.api_key = None;
    }
    let prepared = adapter()
        .prepare_with_secrets(&chat(false), &mut row, &catalog())
        .await
        .unwrap();
    let PreparedRequest::Chat(wire) = prepared else {
        panic!("expected an Eden chat request");
    };
    assert_eq!(wire.http.url.as_str(), endpoint);
    assert_eq!(wire.http.headers["authorization"], authorization);
    assert_eq!(wire.http.headers["x-tenant"], "shared");
}

fn eden_client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

fn eden_runtime(client: &ProxiedClient) -> Arc<RegionalRuntime> {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings: {headers: {x-tenant: shared}}")
    .unwrap();
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(Mutex::new(BTreeMap::from([
            (
                "EDENAI_API_BASE".to_owned(),
                "https://configured/v3".to_owned(),
            ),
            ("EDENAI_API_KEY".to_owned(), "live-key".to_owned()),
        ]))),
    };
    Arc::new(
        RegionalRuntime::new(&config, client, Arc::new(ModelCatalog::default()), secrets).unwrap(),
    )
}

#[rstest]
#[case::chat(chat(false), Some("live-key"), &["EDENAI_API_BASE", "EDENAI_API_KEY"])]
#[case::stream(chat(true), Some("live-key"), &["EDENAI_API_BASE", "EDENAI_API_KEY"])]
#[case::embedding(eden_embedding(), Some("live-key"), &["EDENAI_API_KEY", "EDENAI_API_BASE"])]
#[case::missing(eden_embedding(), None, &["EDENAI_API_KEY"])]
#[tokio::test]
async fn eden_adapter_read_order(
    #[case] request: OperationRequest,
    #[case] key: Option<&str>,
    #[case] expected: &[&str],
) {
    let reader = Arc::new(RecordingReader::default());
    if let Some(value) = key {
        reader
            .answers
            .lock()
            .unwrap()
            .insert("EDENAI_API_KEY".to_owned(), value.to_owned());
    }
    let mut runtime = eden_runtime(&eden_client());
    Arc::get_mut(&mut runtime).unwrap().secrets =
        live_with_reader(Arc::clone(&reader), None, Arc::default());
    let mut row = deployment();
    row.api_base.clear();
    row.api_key = None;
    row.regional = Some(runtime);
    let prepared = adapter()
        .prepare_with_secrets(&request, &mut row, &catalog())
        .await;
    assert_eq!(*reader.reads.lock().unwrap(), expected);
    if key.is_some() {
        prepared.unwrap();
    } else {
        let Err(OperationError::Provider { response }) = prepared else {
            panic!("expected a missing Eden AI key");
        };
        assert_eq!(response.status, 401);
        assert_eq!(response.body, MISSING_KEY_MESSAGE.as_bytes());
    }
}

#[tokio::test]
async fn eden_gateway_projects_buffered_provider_cost() {
    let response = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"cost":0.125}"#,
    );
    let upstream = serve(response, Duration::ZERO).unwrap();
    let mut row = deployment();
    row.api_base = format!("http://{}/v3", upstream.address);
    let provider = adapter();
    let prepared = provider.prepare(&chat(false), &row, &catalog()).unwrap();
    let answer = provider
        .execute(&eden_client(), &prepared, &row)
        .await
        .unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || upstream.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(sent.line.starts_with("POST /v3/chat/completions "));
    assert_eq!(answer.headers()[RESPONSE_COST_HEADER], "0.125");
    assert_eq!(row.api_key.as_ref().unwrap().expose_secret(), "seller-key");
}

// the mock upstream serves the body through the Eden adapter, so its head and lease can carry a second, hand-split relay
async fn eden_served(reply_body: &str) -> (http::Response<()>, Lease, Vec<Vec<u8>>) {
    let headers = [("content-type", "text/event-stream")];
    let response = reply("200 OK", &headers, reply_body);
    let upstream = serve(response, Duration::ZERO).unwrap();
    let mut row = deployment();
    row.api_base = format!("http://{}/v3", upstream.address);
    let provider = adapter();
    let prepared = provider.prepare(&chat(true), &row, &catalog()).unwrap();
    let answer = provider
        .execute(&eden_client(), &prepared, &row)
        .await
        .unwrap();
    let OperationResult::Stream(served) = provider.decode(&prepared, answer).unwrap() else {
        panic!("expected an Eden stream");
    };
    let (head, lease, body) = served.into_parts();
    let whole: Vec<Vec<u8>> = body.try_collect().await.unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || upstream.finish());
    tasks.join_next().await.unwrap().unwrap().unwrap();
    (head, lease, whole)
}

// the downstream parser takes each relayed chunk as it comes
async fn eden_frames(reads: &[&str]) -> Vec<Vec<u8>> {
    let (head, lease, whole) = eden_served(&reads.concat()).await;
    let parts: Vec<io::Result<Vec<u8>>> = reads
        .iter()
        .map(|read| Ok(read.as_bytes().to_vec()))
        .collect();
    let source = StreamResponse::from_stream(head, lease, stream::iter(parts));
    let relayed = with_cost(source);
    let split: Vec<Vec<u8>> = relayed.body_stream().try_collect().await.unwrap();
    assert_eq!(split.concat(), whole.concat());
    let mut downstream = SseParser::default();
    let mut frames = Vec::new();
    for chunk in &split {
        let events = downstream.push(chunk).unwrap();
        assert_eq!(events.len(), 1);
        frames.extend(events);
    }
    frames
}

#[tokio::test]
async fn eden_stream_projects_usage_cost() {
    let late = "data: {\"id\":\"late\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"late\"}}]}\n\n";
    let ended = format!("data: [DONE] \n\n{late}");
    let frames = eden_frames(&[
        "data: {\"id\":\"chat-1\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n\ndata:  \n\n",
        "data: {\"id\":\"chat-1\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"!\"},\"finish_reason\":\"stop\"}],\"usage\":{\"total_tokens\":3},\"cost\":0.125,\"x-edenai-cost\":\"0.25\"}\n\n",
        "data:  \ndata: {\"error\":{\"message\":\"slow down\",\"code\":429}}\n\n",
        ended.as_str(),
        late,
    ])
    .await;
    let [first, second, third, done] = frames.as_slice() else {
        panic!("expected a message, usage, an error and the end marker");
    };
    let message: Object = serde_json::from_slice(first).unwrap();
    let usage: Object = serde_json::from_slice(second).unwrap();
    let error: Object = serde_json::from_slice(third).unwrap();
    assert_eq!(message["choices"][0]["delta"]["content"], "hi");
    assert_eq!(message["choices"][0]["delta"].get("audio"), None);
    assert_eq!(error["error"]["code"], 429_u64);
    assert_eq!(usage["choices"][0]["delta"]["content"], "!");
    assert_eq!(usage["choices"][0]["finish_reason"], "stop");
    assert_eq!(usage["usage"]["cost"].as_f64(), Some(0.125_f64));
    assert_eq!(usage["usage"]["total_tokens"], 3_u64);
    assert!(!usage.contains_key("cost"));
    assert!(!usage.contains_key("x-edenai-cost"));
    assert_eq!(done.as_slice(), b"[DONE]");
}

#[tokio::test]
async fn eden_stream_keeps_data_lines_one_newline_apart() {
    let frames = eden_frames(&[
        "data: {\"id\":\"c\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":",
        "{\"content\":\"hi\"}}]}\ndata: {\"id\":\"c\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"total_tokens\":3},\"cost\":0.5}\n\n",
        "data: [DONE]\n\n",
    ])
    .await;
    let [content, usage, done] = frames.as_slice() else {
        panic!("expected the content line, the usage line and the end marker");
    };
    let text: Object = serde_json::from_slice(content).unwrap();
    let cost: Object = serde_json::from_slice(usage).unwrap();
    assert_eq!(text["choices"][0]["delta"]["content"], "hi");
    assert_eq!(cost["usage"]["cost"].as_f64(), Some(0.5_f64));
    assert_eq!(done.as_slice(), b"[DONE]");
}

#[tokio::test]
async fn eden_stream_relays_each_joined_line_as_its_own_chunk() {
    let line = "data: {\"id\":\"c\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"}}]}\n";
    let joined = format!("{}\n", line.repeat(10_001));
    let frames = eden_frames(&[joined.as_str(), "data: [DONE]\n\n"]).await;
    assert_eq!(frames.len(), 10_002);
    assert_eq!(frames.last().unwrap().as_slice(), b"[DONE]");
}

#[tokio::test]
async fn eden_stream_refuses_a_provider_event_over_the_cap_before_any_frame() {
    let (head, lease, _) = eden_served("data: [DONE]\n\n").await;
    let oversized = [io::Result::Ok(vec![b'a'; 0x0010_0001])];
    let source = StreamResponse::from_stream(head, lease, stream::iter(oversized));
    let mut relayed = with_cost(source).body_stream();
    let error = relayed.next().await.unwrap().unwrap_err();
    assert!(format!("{error:?}").contains("TooLarge"));
}

// the deviation: filling 256 missing tool-call types grows an event under the cap past it, and the route parser refuses it
#[tokio::test]
async fn eden_stream_frame_grown_past_the_cap_is_refused_downstream() {
    let calls: Vec<String> = (0..256_u16)
        .map(|index| format!("{{\"index\":{index},\"id\":\"call_{index}\",\"function\":{{\"name\":\"f\",\"arguments\":\"\"}}}}"))
        .collect();
    let opening =
        "data: {\"id\":\"c\",\"created\":1,\"choices\":[{\"index\":0,\"delta\":{\"content\":\"";
    let padding = "a".repeat(1_031_013);
    let listed = calls.join(",");
    let closing = "]}}],\"cost\":0.5}\n\n";
    let event = [opening, &padding, "\",\"tool_calls\":[", &listed, closing].concat();
    assert_eq!(event.len(), 0x000F_FFF0);
    let (head, lease, _) = eden_served("data: [DONE]\n\n").await;
    let reads = [io::Result::Ok(event.into_bytes())];
    let source = StreamResponse::from_stream(head, lease, stream::iter(reads));
    let relayed: Vec<Vec<u8>> = with_cost(source).body_stream().try_collect().await.unwrap();
    let [frame] = relayed.as_slice() else {
        panic!("expected one normalized frame");
    };
    assert!(frame.len() > 0x0010_0000);
    let typed = frame
        .windows(17)
        .filter(|window| *window == b"\"type\":\"function\"");
    assert_eq!(typed.count(), 256);
    let refused = SseParser::default().push(frame);
    assert!(matches!(refused, Err(SseError::TooLarge)));
}
