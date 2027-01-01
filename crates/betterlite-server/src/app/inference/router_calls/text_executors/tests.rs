#![cfg(test)]

use std::collections::BTreeMap;
use std::str::from_utf8;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::loader::ConfigLoader;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_wrapper::error::class_status;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_semantic::{EmbedError, Embedder as _};
use rstest::rstest;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{BLOCKING_EMBEDDING, EMBEDDING, Intake, intake_fields, parameters, text_executors};

use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::router_calls::embedder::router_embedder;
use crate::app::inference::router_calls::tests::{
    EMBED_CONFIG, answering_upstream, caller, installed,
};
use crate::app::inference::router_calls::{completion_parts, proxy_seam};
use crate::routes::chat::call_hooks::tests::{drain_tasks, posted};
use crate::routes::embeddings::tests::router_logging_calls::ensure_router;
use crate::routes::tests::executor_and_shared;
use crate::server::application;
use crate::server::chat_setup::provider_call::embedding::tests::AZURE_ANSWER;
use crate::state::ServerState;

const INTAKE: &str = r#"{"model":"embed","input":"hi","api_key":"provider-key","azure_ad_token":"entra-token",
        "aws_access_key_id":"access","aws_secret_access_key":"private","aws_session_token":"session",
        "aws_web_identity_token":"identity","client_secret":"client","azure_password":"password",
        "tenant_id":"tenant","client_id":"principal","azure_username":"user","azure_scope":"custom",
        "litellm_trusted_callback_vars":{"langfuse_secret_key":"team-secret","title":"private-title"},
        "langfuse_secret_key":"team-secret","title":"private-title",
        "secret_fields":{"raw_headers":{"authorization":"Bearer intake-header"}},
        "proxy_server_request":{"method":"POST","url":"http://localhost/v1/embeddings",
            "body":{"model":"embed","input":"hi","aws_access_key_id":"snapshot-id",
                "aws_secret_access_key":"snapshot-secret"}}}"#;

#[rstest]
#[case::direct(false)]
#[case::routed(true)]
fn embedding_secrets_stay_out_of_provider_and_cache_fields(
    #[case] routed: bool,
    #[values(EMBEDDING, BLOCKING_EMBEDDING)] call_type: &str,
) {
    let mut request = GenericRequest {
        call_type: call_type.to_owned(),
        args: serde_json::from_str(INTAKE).unwrap(),
        logging: None,
        caller: None,
    };
    if routed {
        let info = serde_json::from_str(r#"{"id":"embed-one"}"#).unwrap();
        request.args.insert("model_info".to_owned(), info);
        let token = Json::Text("attempt-token".to_owned());
        request.args.insert("aws_session_token".to_owned(), token);
    }
    let intake = Intake {
        data: serde_json::from_str(INTAKE).unwrap(),
        id: "call".to_owned(),
        logging: logging(0.0).state,
    };
    let snapshot = intake_fields(&intake.data, call_type);
    let (fields, data) = parameters(&request, Some(&intake)).unwrap();
    let callbacks = &intake.data["litellm_trusted_callback_vars"];
    assert_eq!(callbacks["langfuse_secret_key"], "team-secret");
    for map in [&snapshot, &fields, &data] {
        assert!(!map.contains_key("secret_fields"));
        assert!(!map.contains_key("proxy_server_request"));
        assert!(!map.contains_key("litellm_trusted_callback_vars"));
        assert!(!map.contains_key("langfuse_secret_key"));
        assert!(!map.contains_key("title"));
        let debug = format!("{map:?}");
        assert!(!debug.contains("team-secret"));
        assert!(!debug.contains("intake-header"));
        assert!(!debug.contains("snapshot-id"));
        assert!(!debug.contains("snapshot-secret"));
        assert!(!debug.contains("attempt-token"));
    }
    assert_eq!(data.len(), 2);
    assert_eq!(data["model"], "embed");
    assert_eq!(data["input"], "hi");
    assert_eq!(fields["input"], "hi");
    assert_eq!(fields.len(), 1);
}

async fn call_embedding(config: &str, args: &str) {
    let state = installed(config);
    let seam = proxy_seam(&state).unwrap();
    let completion = completion_parts(&state).unwrap().completion;
    let registered = text_executors(&state, &seam, &completion);
    let request = GenericRequest {
        call_type: EMBEDDING.to_owned(),
        args: serde_json::from_str(args).unwrap(),
        logging: None,
        caller: None,
    };
    let _answer = registered[1].1.call(request).await.unwrap();
}

#[rstest]
#[case::azure_openai("azure", "deployment-token")]
#[case::foundry("azure_ai", "deployment-token")]
#[case::foundry_request_only("azure_ai", "null")]
#[tokio::test]
async fn routed_azure_token_reaches_only_the_transport(
    #[case] provider: &str,
    #[case] configured: &str,
) {
    let upstream = answering_upstream(AZURE_ANSWER);
    let config = format!(
        "model_list:\n  - model_name: embed\n    model_info: {{id: azure-one}}\n    litellm_params: {{model: {provider}/embed-up, api_base: 'http://{}', api_version: '2024-02-01', azure_ad_token: {configured}}}",
        upstream.address
    );
    let args = format!(
        r#"{{"model":"{provider}/embed-up","model_info":{{"id":"azure-one"}},"input":"hello","azure_ad_token":"call-token"}}"#
    );
    call_embedding(&config, &args).await;
    let sent = upstream.finish().unwrap();
    assert!(sent.head.contains("Bearer call-token"));
    assert!(!sent.head.contains("deployment-token"));
    assert!(!sent.body.contains("call-token"));
}

pub(in crate::app::inference::router_calls) async fn check_rows(response: &str) {
    let upstream = answering_upstream(response);
    let config = EMBED_CONFIG.replace("127.0.0.1:1", &upstream.address.to_string());
    let state = installed(&config);
    let seam = proxy_seam(&state).unwrap();
    let completion = completion_parts(&state).unwrap().completion;
    let registered = text_executors(&state, &seam, &completion);
    let names: Vec<_> = registered.iter().map(|(name, _)| name.as_str()).collect();
    assert_eq!(names, ["atext_completion", "aembedding", "embedding"]);
    let request = GenericRequest {
        call_type: String::from("aembedding"),
        args: serde_json::from_str(r#"{"model":"openai/text-embedding-3-small","input":["first","second"],"api_key":"forwarded-key","dimensions":256,"model_info":{"id":"embed-one"}}"#).unwrap(),
        logging: None,
        caller: None,
    };
    let answer = registered[1].1.call(request).await.unwrap();
    let GenericOutcome::Json(Json::Object(body)) = answer else {
        panic!("expected an embedding body");
    };
    let Json::Object(hidden) = &body["_hidden_params"] else {
        panic!("expected the deployment metadata");
    };
    assert_eq!(hidden["model_id"], Json::Text("embed-one".to_owned()));
    assert_eq!(
        hidden["api_base"],
        Json::Text(state.executor.deployments[0].api_base.clone())
    );
    assert!(hidden.contains_key("_response_ms"));
    assert!(hidden.contains_key("additional_headers"));
    assert!(hidden.contains_key("litellm_model_name"));
    let sent = upstream.finish().unwrap();
    assert!(sent.head.contains("Bearer forwarded-key"));
    assert!(sent.body.contains(r#""dimensions":256"#));
    assert!(!sent.body.contains("forwarded-key"));
}

#[tokio::test]
async fn router_error_is_an_embedding_failure() {
    let headers = [("content-type", "application/json")];
    let body = r#"{"error":{"message":"bad input","type":"invalid_request_error"}}"#;
    let upstream = serve(reply("400 Bad Request", &headers, body), Duration::ZERO).unwrap();
    let config = EMBED_CONFIG.replace("127.0.0.1:1", &upstream.address.to_string());
    let state = installed(&config);
    let embedder = router_embedder(&state).unwrap();
    let texts = [String::from("first")];
    let Err(EmbedError::Other(text)) = embedder.embedder("embed", caller()).embed(&texts).await
    else {
        panic!("a failed embedding should propagate through the semantic embedder");
    };
    assert!(text.contains("bad input"), "{text}");
    assert!(upstream.finish().unwrap().body.contains("first"));
}

#[tokio::test]
async fn embedding_provider_headers() {
    let headers = [
        ("content-type", "application/json"),
        ("x-request-id", "failed-attempt"),
    ];
    let body = r#"{"error":{"message":"bad input","type":"invalid_request_error"}}"#;
    let upstream = serve(reply("400 Bad Request", &headers, body), Duration::ZERO).unwrap();
    let config = EMBED_CONFIG.replace("127.0.0.1:1", &upstream.address.to_string());
    let state = installed(&config);
    let seam = proxy_seam(&state).unwrap();
    let completion = completion_parts(&state).unwrap().completion;
    let entries = text_executors(&state, &seam, &completion);
    let args =
        r#"{"model":"openai/text-embedding-3-small","input":"hi","model_info":{"id":"embed-one"}}"#;
    let request = GenericRequest {
        call_type: String::from("aembedding"),
        args: serde_json::from_str(args).unwrap(),
        logging: None,
        caller: None,
    };
    let Err(GenericError::Failed(error)) = entries[1].1.call(request).await else {
        panic!("the executor must forward the provider failure");
    };
    assert_eq!(class_status(&error.cause.class()), Some(400));
    assert_eq!(
        error.response_headers.unwrap().get("x-request-id"),
        Some("failed-attempt")
    );
    assert!(upstream.finish().unwrap().body.contains("hi"));
}

#[tokio::test]
async fn generation_options_reach_text_provider() {
    let upstream = answering_upstream(
        r#"{"id":"cmpl-1","object":"text_completion","created":1700000000,"model":"gpt-3.5-turbo-instruct","choices":[{"text":"hello","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#,
    );
    let config = EMBED_CONFIG
        .replace("127.0.0.1:1", &upstream.address.to_string())
        .replace(
            "openai/text-embedding-3-small",
            "text-completion-openai/gpt-3.5-turbo-instruct",
        );
    let state = installed(&config);
    let seam = proxy_seam(&state).unwrap();
    let completion = completion_parts(&state).unwrap().completion;
    let entries = text_executors(&state, &seam, &completion);
    let args = r#"{"model":"text-completion-openai/gpt-3.5-turbo-instruct","model_info":{"id":"embed-one"},"prompt":"hello","temperature":0.5,"max_tokens":20,"stop":["done"],"num_retries":3,"api_key":"secret"}"#;
    let request = GenericRequest {
        call_type: "atext_completion".to_owned(),
        args: serde_json::from_str(args).unwrap(),
        logging: None,
        caller: None,
    };
    let _answer = entries[0].1.call(request).await.unwrap();
    let sent = upstream.finish().unwrap();
    let body: JsonMap = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(body["max_tokens"], 20_i64);
    assert_eq!(body["temperature"], 0.5_f64);
    assert_eq!(body["stop"][0], "done");
    assert!(!body.contains_key("api_key"));
    assert!(!body.contains_key("model_info"));
    assert!(!body.contains_key("num_retries"));
}

#[tokio::test]
async fn effective_embedding_timeout() {
    let headers = [("content-type", "application/json")];
    let body = r#"{"object":"list","data":[],"model":"embed","usage":{"prompt_tokens":0,"total_tokens":0}}"#;
    let upstream = serve(reply("200 OK", &headers, body), Duration::from_secs(1)).unwrap();
    let config = EMBED_CONFIG.replace("127.0.0.1:1", &upstream.address.to_string());
    let state = installed(&config);
    let seam = proxy_seam(&state).unwrap();
    let completion = completion_parts(&state).unwrap().completion;
    let entries = text_executors(&state, &seam, &completion);
    let args = r#"{"model":"openai/text-embedding-3-small","input":"hello","timeout":0.2,"model_info":{"id":"embed-one"}}"#;
    let request = GenericRequest {
        call_type: "aembedding".to_owned(),
        args: serde_json::from_str(args).unwrap(),
        logging: None,
        caller: None,
    };
    let Err(GenericError::Failed(error)) = entries[1].1.call(request).await else {
        panic!("request timeout should override the deployment deadline");
    };
    assert_eq!(class_status(&error.cause.class()), Some(408));
}

pub(in crate::app::inference::router_calls) async fn check_marengo() {
    let upstream = answering_upstream(
        r#"{"invocationArn":"arn:aws:bedrock:eu-west-1:123456789012:async-invoke/abc"}"#,
    );
    let config = format!(
        "model_list:\n  - model_name: video\n    model_info: {{id: marengo}}\n    litellm_params: {{model: 'bedrock/async_invoke/twelvelabs.marengo-embed-2-7-v1:0', api_base: 'http://{}', aws_region_name: eu-west-1, aws_access_key_id: route-access, aws_secret_access_key: route-secret}}",
        upstream.address
    );
    let args = r#"{"model":"bedrock/async_invoke/twelvelabs.marengo-embed-2-7-v1:0","model_info":{"id":"marengo"},"input":"hello","model_id":"sdk-target","output_s3_uri":"s3://bucket/sdk","textTruncate":"none","embeddingOption":["visual-text"],"num_retries":2,"aws_access_key_id":"attempt-access","aws_session_token":"attempt-session"}"#;
    call_embedding(&config, args).await;
    let sent = upstream.finish().unwrap();
    assert!(sent.head.contains("Credential=attempt-access/"));
    assert!(sent.head.contains("x-amz-security-token: attempt-session"));
    assert!(!sent.body.contains("attempt-session"));
    let fields: JsonMap = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(fields["modelId"], "sdk-target");
    assert_eq!(
        fields["outputDataConfig"]["s3OutputDataConfig"]["s3Uri"],
        "s3://bucket/sdk"
    );
    assert_eq!(fields["modelInput"]["textTruncate"], "none");
    assert_eq!(fields["modelInput"]["embeddingOption"][0], "visual-text");
    assert!(!fields.contains_key("aws_secret_access_key"));
    assert!(!fields.contains_key("num_retries"));
}

const JSON: [(&str, &str); 1] = [("content-type", "application/json")];
const KEY: &str = "OPENAI_API_KEY";
const ORGANIZATION: &str = "OPENAI_ORGANIZATION";
const NEBIUS: &str = "NEBIUS_API_KEY";
const EMBEDDED: &str = r#"{"object":"list","data":[{"object":"embedding","embedding":[0.1],"index":0}],"model":"embed","usage":{"prompt_tokens":1,"total_tokens":1}}"#;
const TEXT_ANSWER: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1700000000,"model":"gpt-3.5-turbo-instruct","choices":[{"text":"hello","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const CHAT_ANSWER: &str = r#"{"id":"chat-1","object":"chat.completion","created":1700000000,"model":"gpt-4o","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}],"usage":{"prompt_tokens":3,"completion_tokens":2,"total_tokens":5}}"#;
const EMBED_BODY: &str = r#"{"model":"routed","input":"hi"}"#;
const PROMPT_BODY: &str = r#"{"model":"routed","prompt":"hi"}"#;
const ANSWERS: [(&str, &str); 3] = [
    (KEY, "managed-key"),
    (ORGANIZATION, "managed-org"),
    (NEBIUS, "nebius-key"),
];

// the application over one routed row, with the recording reader as the Vault manager in Shared.secrets
struct Served {
    app: Router,
    state: Arc<ServerState>,
    reader: Arc<RecordingReader>,
}

fn pairs(values: &[(&str, &str)]) -> BTreeMap<String, String> {
    values
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

async fn routed(params: &str, hosted: &[&str], answers: &[(&str, &str)]) -> Served {
    let source = format!(
        "model_list:\n  - model_name: routed\n    litellm_params: {{{params}}}\nrouter_settings: {{num_retries: 0}}\n"
    );
    let lookup = BTreeMap::new();
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let (chat, shared) = executor_and_shared(&config, BTreeMap::new(), None);
    let tasks = TaskTracker::new();
    let (app, state) = application(&config, chat, Arc::new(shared), &tasks)
        .await
        .unwrap();
    ensure_router(&state);
    let reader = Arc::new(RecordingReader::default());
    *reader.answers.lock().unwrap() = pairs(answers);
    let keys = hosted.iter().map(|name| (*name).to_owned()).collect();
    let live = live_with_reader(Arc::clone(&reader), Some(keys), Arc::default());
    *state.shared.secrets.manager.write().unwrap() = live.lookup.manager.read().unwrap().clone();
    Served { app, state, reader }
}

async fn post(served: &Served, path: &str, body: &str) {
    let response = served
        .app
        .clone()
        .oneshot(posted(path, body))
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let text = from_utf8(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{text}");
}

fn header<'head>(head: &'head str, name: &str) -> Option<&'head str> {
    head.lines()
        .filter_map(|line| line.split_once(": "))
        .find(|(sent, _)| sent.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

#[rstest]
#[case::embedding("openai/text-embedding-3-small", "/v1/embeddings", EMBED_BODY, EMBEDDED, &[KEY])]
#[case::text_completion("openai/gpt-3.5-turbo-instruct", "/v1/completions", PROMPT_BODY, TEXT_ANSWER, &[KEY, ORGANIZATION])]
#[tokio::test]
async fn default_key_managed_key_reaches_each_call(
    #[case] model: &str,
    #[case] path: &str,
    #[case] body: &str,
    #[case] answer: &str,
    #[case] hosted: &[&str],
) {
    let mock = serve_each(vec![reply("200 OK", &JSON, answer); 2]).unwrap();
    let params = format!("model: {model}, api_base: 'http://{}/v1'", mock.address);
    let served = routed(&params, hosted, &[(KEY, "one")]).await;
    post(&served, path, body).await;
    *served.reader.answers.lock().unwrap() = pairs(&[(KEY, "two")]);
    post(&served, path, body).await;
    let sent = mock.finish().unwrap();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].line, format!("POST {path} HTTP/1.1"));
    assert_eq!(header(&sent[0].head, "authorization"), Some("Bearer one"));
    assert_eq!(header(&sent[1].head, "authorization"), Some("Bearer two"));
    assert_eq!(header(&sent[1].head, "openai-organization"), None);
    assert_eq!(*served.reader.reads.lock().unwrap(), [KEY, KEY]);
    drain_tasks(&served.state).await;
}

const BASE_URL: &str = "OPENAI_BASE_URL";
const API_BASE: &str = "OPENAI_API_BASE";
const REFUSED: &str = "http://127.0.0.1:1/v1";
const EMBED_CALL: [&str; 4] = [
    "openai/text-embedding-3-small",
    "/v1/embeddings",
    EMBED_BODY,
    EMBEDDED,
];
const TEXT_CALL: [&str; 4] = [
    "openai/gpt-3.5-turbo-instruct",
    "/v1/completions",
    PROMPT_BODY,
    TEXT_ANSWER,
];

// one attempt after the manager and the live map moved to a fresh upstream, which must receive it
async fn attempt_at_fresh_base(served: &Served, call: [&str; 4], fallback: Option<&str>) {
    let [_model, path, body, answer] = call;
    let mock = serve(reply("200 OK", &JSON, answer), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1", mock.address);
    *served.reader.answers.lock().unwrap() = pairs(&[(BASE_URL, base.as_str())]);
    let mapped = fallback.unwrap_or(base.as_str());
    let live = &served.state.shared.live_secrets.environment;
    *live.lock().await = pairs(&[(BASE_URL, ""), (API_BASE, mapped)]);
    post(served, path, body).await;
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, format!("POST {path} HTTP/1.1"));
    assert_eq!(header(&sent.head, "authorization"), Some("Bearer own"));
}

// a row without api_base sends each attempt to the base the manager or the live map holds at that attempt
#[rstest]
#[case::manager_base_url(&[BASE_URL], Some(REFUSED), &[BASE_URL, BASE_URL])]
#[case::map_api_base_fallback(&[], None, &[])]
#[tokio::test]
async fn default_key_base_follows_each_attempt(
    #[values(EMBED_CALL, TEXT_CALL)] call: [&str; 4],
    #[case] hosted: &[&str],
    #[case] fallback: Option<&str>,
    #[case] names: &[&str],
) {
    let [model, ..] = call;
    let params = format!("model: {model}, api_key: own");
    let served = routed(&params, hosted, &[]).await;
    attempt_at_fresh_base(&served, call, fallback).await;
    attempt_at_fresh_base(&served, call, fallback).await;
    assert_eq!(*served.reader.reads.lock().unwrap(), names);
    drain_tasks(&served.state).await;
}

#[rstest]
#[case::outside_hosted_keys("openai/text-embedding-3-small", "", &[NEBIUS], "Bearer live-key", &[])]
#[case::row_key("openai/text-embedding-3-small", ", api_key: own", &[KEY], "Bearer own", &[])]
#[case::organization("openai/text-embedding-3-small", ", api_key: own, organization: row-org", &[ORGANIZATION], "Bearer own", &[ORGANIZATION])]
#[case::nebius("nebius/BAAI/bge-en-icl", "", &[NEBIUS], "Bearer nebius-key", &[NEBIUS])]
#[tokio::test]
async fn default_key_embedding_reads(
    #[case] model: &str,
    #[case] key: &str,
    #[case] hosted: &[&str],
    #[case] bearer: &str,
    #[case] names: &[&str],
) {
    let mock = serve(reply("200 OK", &JSON, EMBEDDED), Duration::ZERO).unwrap();
    let params = format!(
        "model: {model}, api_base: 'http://{}/v1'{key}",
        mock.address
    );
    let served = routed(&params, hosted, &ANSWERS).await;
    let live = &served.state.shared.live_secrets.environment;
    live.lock()
        .await
        .insert(KEY.to_owned(), "live-key".to_owned());
    post(&served, "/v1/embeddings", EMBED_BODY).await;
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/embeddings HTTP/1.1");
    assert_eq!(header(&sent.head, "authorization"), Some(bearer));
    assert_eq!(header(&sent.head, "openai-organization"), None);
    assert_eq!(*served.reader.reads.lock().unwrap(), names);
    drain_tasks(&served.state).await;
}

#[rstest]
#[case::chat_backed("openai/gpt-4o", Some("managed-org"), &[ORGANIZATION])]
#[case::bridged_groq("groq/llama-3.1-8b-instant", None, &[])]
#[tokio::test]
async fn default_key_text_completion_organization(
    #[case] model: &str,
    #[case] organization: Option<&str>,
    #[case] names: &[&str],
) {
    let mock = serve(reply("200 OK", &JSON, CHAT_ANSWER), Duration::ZERO).unwrap();
    let params = format!(
        "model: {model}, api_base: 'http://{}/v1', api_key: own",
        mock.address
    );
    let served = routed(&params, &[ORGANIZATION], &ANSWERS).await;
    post(&served, "/v1/completions", PROMPT_BODY).await;
    let sent = mock.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/chat/completions HTTP/1.1");
    assert_eq!(header(&sent.head, "authorization"), Some("Bearer own"));
    assert_eq!(header(&sent.head, "openai-organization"), organization);
    assert_eq!(*served.reader.reads.lock().unwrap(), names);
    drain_tasks(&served.state).await;
}
