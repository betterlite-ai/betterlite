#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::regional_host_keys::{Environment, Settings as RegionalKeys};
use betterlite_context::non_default_params::Params;
use betterlite_core::api::responses_create::deps::CreateCapabilities as _;
use betterlite_core::api::responses_create_http::config::{
    CreateConfig as _, CreateParams, CreateTransformRequest, Headers,
};
use betterlite_core::api::responses_parameters::provider::ResponsesParamProvider as _;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_openai::response_input::ResponsesInput;
use betterlite_prompts::arguments::json::{Json as PromptJson, Object};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::SecretString;
use serde_json::Number;
use tokio::sync::Mutex as AsyncMutex;
use tower::ServiceExt as _;

use super::VolcengineProvider;
use crate::routes::tests::router;
use crate::routes::tests::state_for;

const MODEL: &str = "volcengine/doubao-seed-2-0-pro-260215";
const REPLY: &str = r#"{"id":"resp_volc","object":"response","created_at":1741476542,"status":"completed","model":"doubao-seed-2-0-pro-260215","output":[{"type":"message","id":"msg_volc","status":"completed","role":"assistant","content":[{"type":"output_text","text":"hello","annotations":[]}]}],"parallel_tool_calls":true,"tools":[],"tool_choice":"auto","usage":{"input_tokens":2,"output_tokens":3,"total_tokens":5}}"#;
const MISSING_KEY: &str =
    "Volcengine API key is required. Set ARK_API_KEY / VOLCENGINE_API_KEY or pass api_key.";
const UNREACHABLE: &str = "http://127.0.0.1:9/api/v3";

// a gateway with one deployment named volc, whose secret manager cell holds the recording reader
fn gateway(params: &str, settings: &str, reader: &Arc<RecordingReader>) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&format!(
        "model_list:\n  - model_name: volc\n    litellm_params:\n{params}general_settings:\n  master_key: sk-volc-master\nrouter_settings:\n  num_retries: 0\n{settings}"
    ))
    .expect("the config loads");
    let state = state_for(&config);
    let recorded = live_with_reader(
        Arc::clone(reader),
        None,
        Arc::clone(&state.shared.live_secrets.environment),
    );
    let manager = recorded
        .lookup
        .manager
        .read()
        .expect("the recorded manager")
        .clone();
    *state
        .shared
        .live_secrets
        .lookup
        .manager
        .write()
        .expect("the route's manager cell") = manager;
    router(state, Router::new(), Router::new())
}

async fn post(app: Router, body: &str) -> (StatusCode, String) {
    let request = Request::post("/v1/responses")
        .header("authorization", "Bearer sk-volc-master")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("the request builds");
    let response = app.oneshot(request).await.expect("the route answers");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 0x0010_0000)
        .await
        .expect("the body reads");
    let text = String::from_utf8(bytes.to_vec()).expect("the body is text");
    (status, text)
}

// the Volcengine names the reader was asked for, each once, in the order of the first ask
fn asked(reader: &RecordingReader) -> Vec<String> {
    let reads = reader.reads.lock().expect("the reads").clone();
    let mut names = Vec::new();
    for name in reads {
        let volcengine = name.starts_with("ARK_") || name.starts_with("VOLCENGINE_");
        if volcengine && !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

fn answer(reader: &RecordingReader, name: &str, value: &str) {
    reader
        .answers
        .lock()
        .expect("the answers")
        .insert(name.to_owned(), value.to_owned());
}

fn at<'json>(value: &'json Json, path: &[&str]) -> Option<&'json Json> {
    let mut current = value;
    for name in path {
        let Json::Object(fields) = current else {
            return None;
        };
        current = fields.get(*name)?;
    }
    Some(current)
}

fn text(value: &str) -> Json {
    Json::Text(value.to_owned())
}

fn number(value: i32) -> Json {
    Json::Number(Number::from(value))
}

// a mock Volcengine endpoint and the litellm_params lines of a deployment with a key that points at it
fn keyed_upstream(content_type: &str, body: &str) -> (Serving, String) {
    let serving = serve(
        reply("200 OK", &[("content-type", content_type)], body),
        Duration::ZERO,
    )
    .expect("the upstream serves");
    let params = format!(
        "      model: {MODEL}\n      api_base: http://{}/api/v3\n      api_key: sk-volc-deployment\n",
        serving.address
    );
    (serving, params)
}

fn relayed_events(streamed: &str) -> Vec<Json> {
    streamed
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .filter(|payload| *payload != "[DONE]")
        .map(|payload| serde_json::from_str(payload).expect("each event is JSON"))
        .collect()
}

#[tokio::test]
async fn volcengine_create_posts_the_sanitized_body_to_the_native_endpoint() {
    let (upstream, params) = keyed_upstream("application/json", REPLY);
    let reader = Arc::new(RecordingReader::default());
    let app = gateway(&params, "litellm_settings:\n  drop_params: true\n", &reader);
    let body = r#"{"model":"volc","input":"hello","instructions":"be brief","max_output_tokens":5,"parallel_tool_calls":true}"#;
    let (status, answered) = post(app, body).await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    let returned: Json = serde_json::from_str(&answered).expect("the answer is JSON");
    assert_eq!(at(&returned, &["object"]), Some(&text("response")));
    assert_eq!(at(&returned, &["created_at"]), Some(&number(1_741_476_542)));
    let sent = upstream.finish().expect("the upstream request");
    assert_eq!(sent.line, "POST /api/v3/responses HTTP/1.1");
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer sk-volc-deployment"),
        "{}",
        sent.head
    );
    let request: Json = serde_json::from_str(&sent.body).expect("the request is JSON");
    assert_eq!(
        at(&request, &["model"]),
        Some(&text("doubao-seed-2-0-pro-260215"))
    );
    assert_eq!(at(&request, &["instructions"]), Some(&text("be brief")));
    // the OpenAI arm would raise the floor to 16; the Volcengine config sends the value as given
    assert_eq!(at(&request, &["max_output_tokens"]), Some(&number(5)));
    assert_eq!(at(&request, &["parallel_tool_calls"]), None);
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn volcengine_stream_relays_the_events_with_their_missing_fields_filled() {
    let created = r#"{"type":"response.created","sequence_number":0,"response":{"id":"resp_volc","object":"response","created_at":1741476542,"status":"in_progress","model":"doubao-seed-2-0-pro-260215"}}"#;
    let delta = r#"{"type":"response.output_text.delta","sequence_number":1,"item_id":"msg_volc","delta":"hello"}"#;
    let completed =
        format!(r#"{{"type":"response.completed","sequence_number":2,"response":{REPLY}}}"#);
    let events =
        format!("data: {created}\n\ndata: {delta}\n\ndata: {completed}\n\ndata: [DONE]\n\n");
    let (upstream, params) = keyed_upstream("text/event-stream", &events);
    let reader = Arc::new(RecordingReader::default());
    let app = gateway(&params, "", &reader);
    let (status, streamed) = post(app, r#"{"model":"volc","input":"hello","stream":true}"#).await;
    assert_eq!(status, StatusCode::OK, "{streamed}");
    let relayed = relayed_events(&streamed);
    let mut kinds = relayed.iter().map(|event| at(event, &["type"]));
    assert_eq!(kinds.next(), Some(Some(&text("response.created"))));
    assert_eq!(
        kinds.next(),
        Some(Some(&text("response.output_text.delta")))
    );
    assert_eq!(kinds.next(), Some(Some(&text("response.completed"))));
    let output = relayed
        .first()
        .and_then(|event| at(event, &["response", "output"]));
    assert_eq!(output, Some(&Json::List(Vec::new())));
    let filled = relayed.get(1).expect("the delta event");
    assert_eq!(at(filled, &["output_index"]), Some(&number(0)));
    assert_eq!(at(filled, &["content_index"]), Some(&number(0)));
    assert_eq!(at(filled, &["delta"]), Some(&text("hello")));
    let sent = upstream.finish().expect("the upstream request");
    assert_eq!(sent.line, "POST /api/v3/responses HTTP/1.1");
}

#[tokio::test]
async fn volcengine_without_a_key_asks_ark_then_volcengine_and_answers_the_value_error() {
    let params = format!("      model: {MODEL}\n      api_base: {UNREACHABLE}\n");
    let reader = Arc::new(RecordingReader::default());
    let app = gateway(&params, "", &reader);
    let (status, answered) = post(app, r#"{"model":"volc","input":"hello"}"#).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{answered}");
    assert!(answered.contains(MISSING_KEY), "{answered}");
    assert_eq!(asked(&reader), ["ARK_API_KEY", "VOLCENGINE_API_KEY"]);
}

#[tokio::test]
async fn volcengine_ark_key_answered_leaves_the_volcengine_key_unasked() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], REPLY),
        Duration::ZERO,
    )
    .expect("the upstream serves");
    let params = format!(
        "      model: {MODEL}\n      api_base: http://{}/api/v3\n",
        upstream.address
    );
    let reader = Arc::new(RecordingReader::default());
    answer(&reader, "ARK_API_KEY", "sk-ark-reader");
    answer(&reader, "VOLCENGINE_API_KEY", "sk-volcengine-reader");
    let app = gateway(&params, "", &reader);
    let (status, answered) = post(app, r#"{"model":"volc","input":"hello"}"#).await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    let sent = upstream.finish().expect("the upstream request");
    let head = sent.head.to_lowercase();
    assert!(
        head.contains("authorization: bearer sk-ark-reader"),
        "{}",
        sent.head
    );
    assert_eq!(asked(&reader), ["ARK_API_KEY"]);
}

#[tokio::test]
async fn volcengine_deployment_leaves_another_provider_on_its_own_arm() {
    let upstream = serve(
        reply("200 OK", &[("content-type", "application/json")], REPLY),
        Duration::ZERO,
    )
    .expect("the upstream serves");
    let params = format!(
        "      model: openai/gpt-4o\n      api_base: http://{}/v1\n      api_key: sk-openai\n",
        upstream.address
    );
    let reader = Arc::new(RecordingReader::default());
    let app = gateway(&params, "", &reader);
    let body = r#"{"model":"volc","input":"hello","max_output_tokens":5}"#;
    let (status, answered) = post(app, body).await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    let sent = upstream.finish().expect("the upstream request");
    assert_eq!(sent.line, "POST /v1/responses HTTP/1.1");
    let request: Json = serde_json::from_str(&sent.body).expect("the request is JSON");
    assert_eq!(at(&request, &["max_output_tokens"]), Some(&number(16)));
    assert!(asked(&reader).is_empty());
}

fn provider<'env>(
    globals: &'env RegionalKeys,
    reader: &Arc<RecordingReader>,
) -> VolcengineProvider<'env> {
    let environment = Arc::new(AsyncMutex::new(BTreeMap::new()));
    VolcengineProvider {
        secrets: live_with_reader(Arc::clone(reader), None, environment),
        globals,
        normalize: Ok,
    }
}

#[tokio::test]
async fn volcengine_global_key_and_base_come_before_the_environment() {
    let globals = RegionalKeys {
        api_key: Some(SecretString::from("sk-global")),
        api_base: Some(String::from("https://global.example")),
        headers: None,
        gigachat_key: None,
        nlp_cloud_key: None,
        environment: Environment::default(),
    };
    let reader = Arc::new(RecordingReader::default());
    answer(&reader, "ARK_API_KEY", "sk-ark-reader");
    answer(&reader, "VOLCENGINE_API_BASE", "https://volcengine.example");
    let config = provider(&globals, &reader);
    let headers = config
        .validate_environment(Headers::new(), MODEL, &CreateParams::default())
        .await
        .expect("the global key resolves");
    assert_eq!(
        headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-global")
    );
    let url = config
        .complete_url(&CreateParams::default())
        .await
        .expect("the url resolves");
    assert_eq!(url, "https://global.example/api/v3/responses");
    assert!(asked(&reader).is_empty());
}

#[rstest]
#[case::volcengine_first(
    Some("https://volcengine.example"),
    "https://volcengine.example/api/v3/responses",
    &["VOLCENGINE_API_BASE"]
)]
#[case::ark_after_volcengine(
    None,
    "https://ark.example/api/v3/responses",
    &["VOLCENGINE_API_BASE", "ARK_API_BASE"]
)]
#[tokio::test]
async fn volcengine_base_reads_volcengine_before_ark(
    #[case] volcengine_base: Option<&str>,
    #[case] expected: &str,
    #[case] names: &[&str],
) {
    let globals = RegionalKeys::default();
    let reader = Arc::new(RecordingReader::default());
    if let Some(base) = volcengine_base {
        answer(&reader, "VOLCENGINE_API_BASE", base);
    }
    answer(&reader, "ARK_API_BASE", "https://ark.example");
    let url = provider(&globals, &reader)
        .complete_url(&CreateParams::default())
        .await
        .expect("the url resolves");
    assert_eq!(url, expected);
    assert_eq!(asked(&reader), names);
}

#[test]
fn volcengine_params_keep_the_documented_keys_unclamped() {
    let globals = RegionalKeys::default();
    let reader = Arc::new(RecordingReader::default());
    let config = provider(&globals, &reader);
    assert_eq!(config.name(), "volcengine");
    assert!(config.supports_native_file_search());
    assert!(!config.should_fake_stream(MODEL, Some(true), "volcengine"));
    let supported = config
        .supported_params(MODEL)
        .expect("the params")
        .expect("a supported list");
    assert!(supported.iter().any(|name| name == "thinking"));
    assert!(!supported.iter().any(|name| name == "metadata"));
    let mut given = Params::new();
    given.insert(
        String::from("max_output_tokens"),
        JsonValue::Number(Number::from(5_i32)),
    );
    given.insert(String::from("parallel_tool_calls"), JsonValue::Bool(true));
    given.insert(String::from("metadata"), JsonValue::Bool(true));
    let mapped = config
        .map_params(&given, MODEL, false)
        .expect("the params map");
    assert_eq!(
        mapped.get("max_output_tokens"),
        Some(&JsonValue::Number(Number::from(5_i32)))
    );
    assert!(!mapped.contains_key("parallel_tool_calls"));
    assert!(!mapped.contains_key("metadata"));
}

#[test]
fn volcengine_request_filters_extra_body_by_the_documented_keys() {
    let globals = RegionalKeys::default();
    let reader = Arc::new(RecordingReader::default());
    let mut extra = Object::new();
    extra.insert(String::from("thinking"), PromptJson::Bool(true));
    extra.insert(String::from("unknown"), PromptJson::Bool(true));
    let mut optional = Object::new();
    optional.insert(String::from("extra_body"), PromptJson::Object(extra));
    optional.insert(String::from("user"), PromptJson::Text(String::from("u-1")));
    let input = ResponsesInput::Text(String::from("hello"));
    let body = provider(&globals, &reader)
        .transform_request(&CreateTransformRequest {
            model: "doubao-seed-2-0-pro-260215",
            input: &input,
            optional_params: &optional,
            params: &CreateParams::default(),
            headers: &Headers::new(),
        })
        .expect("the request transforms");
    let mut kept = Object::new();
    kept.insert(String::from("thinking"), PromptJson::Bool(true));
    assert_eq!(body.get("extra_body"), Some(&PromptJson::Object(kept)));
    assert_eq!(body.get("user"), None);
    assert_eq!(
        body.get("model"),
        Some(&PromptJson::Text(String::from(
            "doubao-seed-2-0-pro-260215"
        )))
    );
}
