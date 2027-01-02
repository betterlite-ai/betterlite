#![cfg(test)]

mod http_uploads;
mod mirror;
mod uploads;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::audio_file_input::ProcessedAudioFile;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_redis::redis_connection_settings::model::settings::RedisOverrides;
use betterlite_router::router_observations::logged::request_facts;
use futures_util::StreamExt as _;
use rstest::rstest;

use super::{refused, user_config_router};
use crate::app::inference::attempt_metadata::tests::logging;
use crate::app::inference::response_cache::tests::memory_cache;
use crate::app::inference::router_calls::audio_executors::{MEDIA_KEY, SPEECH, TRANSCRIPTION};
use crate::app::inference::router_calls::responses_read_executors::route::route_request;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::tests::state_from;
use crate::app::inference::router_routing::realtime;
use crate::cache_routes::live::LiveCache;
use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::MessagesOutcome;
use crate::sse_data_generator::types::ItemStream;
use crate::state::ServerState;

const ANSWER: &str = r#"{"id":"answer","model":"gpt-4o","object":"chat.completion","created":1,"choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
const CHAT_STREAM: &str = include_str!("../../google_sdk_call/fixtures/chat_stream.sse");
const UNREACHABLE: &str = "127.0.0.1:1";
const NO_DEPLOYMENT: &str = "There are no healthy deployments for this model";
const TEXT_ANSWER: &str = r#"{"id":"cmpl-1","object":"text_completion","created":1,"model":"gpt-3.5-turbo-instruct","choices":[{"text":"hello","index":0,"logprobs":null,"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1,"total_tokens":2}}"#;
const IMAGE_ANSWER: &str = r#"{"created":1,"data":[{"url":"https://example.invalid/cat.png"}]}"#;
const OCR: &str =
    r#"{"pages":[{"index":0,"markdown":"Answer"}],"usage_info":{"pages_processed":1}}"#;
const GEMINI_ANSWER: &str = include_str!("../../google_sdk_call/fixtures/gemini_answer.json");
const EMBEDDING_ANSWER: &str = r#"{"object":"list","data":[{"object":"embedding","index":0,"embedding":[0.5]}],"model":"text-embedding-3-small","usage":{"prompt_tokens":1,"total_tokens":1}}"#;

// config.yaml serves proxy-model and vs-group on the proxy's own host with its own key, and a team-a row whose id is team-row
fn proxy(address: &str) -> Arc<ServerState> {
    let config = format!(
        "model_list:\n  - model_name: proxy-model\n    model_info:\n      id: proxy-one\n    litellm_params:\n      model: openai/gpt-4o\n      api_base: http://{address}/v1\n      api_key: proxy-key\n  - model_name: vs-group\n    model_info:\n      id: proxy-vs\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}\n      api_key: proxy-key\n  - model_name: team-embedding\n    model_info:\n      id: team-row\n      team_id: team-a\n    litellm_params:\n      model: openai/text-embedding-3-small\n      api_base: http://{address}/v1\n      api_key: proxy-key\nrouter_settings:\n  routing_strategy: simple-shuffle\n  num_retries: 0\n  allowed_fails: 0\n"
    );
    let environment = BTreeMap::from([
        (String::from("INITIAL_RETRY_DELAY"), String::from("0")),
        (String::from("MAX_RETRY_DELAY"), String::from("0")),
        (String::from("JITTER"), String::from("0")),
    ]);
    let state = state_from(&config, &environment);
    let installed = state.shared.router.install_from_config(
        &state.config,
        false,
        RouterConstruction::default(),
    );
    assert!(installed.unwrap());
    state
}

fn serving(content_type: &str, body: &str) -> Serving {
    let headers = [("content-type", content_type)];
    serve(reply("200 OK", &headers, body), Duration::ZERO).unwrap()
}

fn json(text: &str) -> JsonValue {
    serde_json::from_str(text).unwrap()
}

fn map(text: &str) -> JsonMap {
    serde_json::from_str(text).unwrap()
}

// a user_config whose one row is model_name on the host, with the user's own key
fn user_config(model_name: &str, model: &str, base: &str) -> JsonValue {
    json(&format!(
        r#"{{"model_list":[{{"model_name":"{model_name}","model_info":{{"id":"user-one"}},"litellm_params":{{"model":"{model}","api_base":"{base}","api_key":"user-key"}}}}]}}"#
    ))
}

fn chat(model: &str, stream: bool) -> JsonMap {
    map(&format!(
        r#"{{"model":"{model}","stream":{stream},"messages":[{{"role":"user","content":"hi"}}]}}"#
    ))
}

// a key whose fields are the JSON object given
fn key(fields: &str) -> Arc<UserAPIKeyAuth> {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    Arc::new(UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).unwrap())
}

fn call_failure(answer: Result<MessagesOutcome, MessagesCallError>) -> (u16, String) {
    let Err(error) = answer else {
        panic!("the call answered");
    };
    (error.status(), error.to_string())
}

#[tokio::test]
async fn acompletion_reaches_the_user_row_with_the_users_key_and_logging() {
    let upstream = serving("application/json", ANSWER);
    let state = proxy(UNREACHABLE);
    let base = format!("http://{}/v1", upstream.address);
    let config = user_config("client-model", "openai/gpt-4o", &base);
    let handle = logging(0.0_f64);
    let answer = user_config_router(&state, None)
        .route(
            "acompletion",
            config,
            chat("client-model", false),
            Some(Arc::clone(&handle.state)),
        )
        .await
        .unwrap();
    let MessagesOutcome::Message { body, .. } = answer else {
        panic!("the chat call streamed");
    };
    assert_eq!(body.get("id").and_then(JsonValue::as_str), Some("answer"));
    let taken = upstream.finish().unwrap();
    assert_eq!(taken.line, "POST /v1/chat/completions HTTP/1.1");
    let head = taken.head.to_lowercase();
    assert!(head.contains("authorization: bearer user-key"), "{head}");
    let params = handle.state.lock().unwrap().litellm_params.clone();
    assert_eq!(request_facts(&params).deployment_id, Some("user-one"));
}

// the user router's one row belongs to team-a, so Router.should_include_deployment hides it from a team-b key
#[rstest]
#[case::owner("team-a", true)]
#[case::other_team("team-b", false)]
#[tokio::test]
async fn the_callers_team_picks_the_user_routers_rows(#[case] team: &str, #[case] served: bool) {
    let upstream = serving("application/json", ANSWER);
    let state = proxy(UNREACHABLE);
    let config = json(&format!(
        r#"{{"model_list":[{{"model_name":"client-model","model_info":{{"id":"user-one","team_id":"team-a"}},"litellm_params":{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"user-key"}}}}]}}"#,
        upstream.address
    ));
    let answer = user_config_router(&state, Some(key(&format!(r#"{{"team_id":"{team}"}}"#))))
        .route("acompletion", config, chat("client-model", false), None)
        .await;
    assert_eq!(answer.is_ok(), served);
    assert_eq!(upstream.finish().is_ok(), served);
}

#[rstest]
#[case::read_owner("team-a", true)]
#[case::read_other("team-b", false)]
#[tokio::test]
async fn a_responses_read_selects_with_the_callers_team(#[case] team: &str, #[case] served: bool) {
    let response = r#"{"id":"resp_read","model":"read-model","object":"response","created_at":1,"status":"completed","output":[]}"#;
    let upstream = serving("application/json", response);
    let state = proxy(UNREACHABLE);
    let data = map(&format!(
        r#"{{"model":"client-model","response_id":"resp_read","litellm_call_id":"read-call","user_config":{{"num_retries":0,"model_list":[{{"model_name":"client-model","model_info":{{"id":"user-one","team_id":"team-a"}},"litellm_params":{{"model":"openai/read-model","api_base":"http://{}/v1","api_key":"user-key"}}}}]}}}}"#,
        upstream.address
    ));
    let caller = key(&format!(r#"{{"team_id":"{team}"}}"#));
    let answer = Box::pin(route_request(
        &state,
        "aget_responses",
        data,
        caller.as_ref(),
        None,
    ))
    .await;
    assert_eq!(answer.is_ok(), served);
    assert_eq!(upstream.finish().is_ok(), served);
}

#[rstest]
#[case::session_owner("team-a", true)]
#[case::session_other("team-b", false)]
#[tokio::test]
async fn a_realtime_session_selects_with_the_callers_team(
    #[case] team: &str,
    #[case] served: bool,
) {
    let upstream = serving("application/json", r#"{"value":"temporary"}"#);
    let state = proxy(UNREACHABLE);
    let fields = serde_json::from_str(&format!(
        r#"{{"model":"voice","session":{{}},"user_config":{{"num_retries":0,"model_list":[{{"model_name":"voice","model_info":{{"id":"user-one","team_id":"team-a"}},"litellm_params":{{"model":"openai/gpt-realtime","api_base":"http://{}","api_key":"user-key"}}}}]}}}}"#,
        upstream.address
    )).unwrap();
    let caller = key(&format!(r#"{{"team_id":"{team}"}}"#));
    let answer = Box::pin(realtime::send(
        &state,
        "acreate_realtime_client_secret",
        &fields,
        Some(&caller),
    ))
    .await;
    assert_eq!(answer.is_ok(), served);
    assert_eq!(upstream.finish().is_ok(), served);
}

// the user row reuses the proxy row's id proxy-vs, and the embedding step still resolves it on the user router
#[tokio::test]
async fn an_embedding_resolves_its_deployment_id_on_the_user_router() {
    let upstream = serving("application/json", EMBEDDING_ANSWER);
    let proxy_host = serving("application/json", EMBEDDING_ANSWER);
    let state = proxy(&proxy_host.address.to_string());
    let config = json(&format!(
        r#"{{"model_list":[{{"model_name":"client-model","model_info":{{"id":"proxy-vs"}},"litellm_params":{{"model":"openai/text-embedding-3-large","api_base":"http://{}/v1","api_key":"user-key"}}}}]}}"#,
        upstream.address
    ));
    let data = map(r#"{"model":"client-model","input":"hi"}"#);
    user_config_router(&state, None)
        .route("aembedding", config, data, None)
        .await
        .unwrap();
    let taken = upstream.finish().unwrap();
    assert!(
        taken.body.contains("text-embedding-3-large"),
        "{}",
        taken.body
    );
    assert!(matches!(proxy_host.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_streamed_answer_reads_after_the_user_router_is_gone() {
    let upstream = serving("text/event-stream", CHAT_STREAM);
    let state = proxy(UNREACHABLE);
    let base = format!("http://{}/v1", upstream.address);
    let config = user_config("client-model", "openai/gpt-4o", &base);
    let answer = user_config_router(&state, None)
        .route("acompletion", config, chat("client-model", true), None)
        .await
        .unwrap();
    let MessagesOutcome::Stream { source, .. } = answer else {
        panic!("the streamed call answered a message");
    };
    let items: Vec<_> = source.items.collect().await;
    assert!(!items.is_empty());
    assert!(items.iter().all(Result::is_ok));
    upstream.finish().unwrap();
}

#[tokio::test]
async fn a_model_outside_the_user_router_answers_no_deployment() {
    let upstream = serving("application/json", ANSWER);
    let state = proxy(&upstream.address.to_string());
    let base = format!("http://{UNREACHABLE}/v1");
    let config = user_config("client-model", "openai/gpt-4o", &base);
    let answer = user_config_router(&state, None)
        .route("acompletion", config, chat("proxy-model", false), None)
        .await;
    let (status, message) = call_failure(answer);
    assert_eq!(status, 400_u16);
    assert!(message.contains(NO_DEPLOYMENT), "{message}");
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_config_without_model_list_has_no_deployment() {
    let upstream = serving("application/json", ANSWER);
    let state = proxy(&upstream.address.to_string());
    let answer = user_config_router(&state, None)
        .route("acompletion", json("{}"), chat("proxy-model", false), None)
        .await;
    let (status, message) = call_failure(answer);
    assert_eq!(status, 400_u16);
    assert!(message.contains(NO_DEPLOYMENT), "{message}");
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn a_vector_file_create_reaches_the_users_vs_group_row() {
    let user_host = serving("application/json", r#"{"id":"file-1"}"#);
    let proxy_host = serving("application/json", r#"{"id":"file-1"}"#);
    let state = proxy(&proxy_host.address.to_string());
    let base = format!("http://{}", user_host.address);
    let config = user_config("vs-group", "openai/text-embedding-3-small", &base);
    let data = map(r#"{"model":"vs-group","vector_store_id":"vs_a","file_id":"file-1"}"#);
    let handle = logging(0.0_f64);
    let answer = user_config_router(&state, None)
        .route(
            "avector_store_file_create",
            config,
            data,
            Some(Arc::clone(&handle.state)),
        )
        .await
        .unwrap();
    let MessagesOutcome::Message { body, hidden } = answer else {
        panic!("file calls do not stream");
    };
    assert_eq!(body.get("id").and_then(JsonValue::as_str), Some("file-1"));
    // the attempt stamps the request's logging call id into the answer's hidden params
    assert_eq!(
        hidden.get("litellm_call_id").and_then(JsonValue::as_str),
        Some("state-call")
    );
    let taken = user_host.finish().unwrap();
    assert_eq!(taken.line, "POST /vector_stores/vs_a/files HTTP/1.1");
    let head = taken.head.to_lowercase();
    assert!(head.contains("authorization: bearer user-key"), "{head}");
    assert!(matches!(proxy_host.finish(), Err(FixtureError::NoRequest)));
}

// a table call selects on the user router under the caller: a team sees only its own row, and a key granted one access group only that group's row, so team-b and group-b reach the unreachable one
#[rstest]
#[case::team_owner(key(r#"{"team_id":"team-a"}"#), true)]
#[case::other_team(key(r#"{"team_id":"team-b"}"#), false)]
#[case::granted_group(key(r#"{"models":["group-a"]}"#), true)]
#[case::other_group(key(r#"{"models":["group-b"]}"#), false)]
#[tokio::test]
async fn a_table_call_selects_the_user_rows_the_caller_may_use(
    #[case] caller: Arc<UserAPIKeyAuth>,
    #[case] served: bool,
) {
    let user_host = serving("application/json", r#"{"id":"file-1"}"#);
    let state = proxy(UNREACHABLE);
    let row = r#""litellm_params":{"model":"openai/text-embedding-3-small","api_key":"user-key","api_base":"http://"#;
    let config = json(&format!(
        r#"{{"num_retries":0,"model_list":[{{"model_name":"vs-group","model_info":{{"id":"user-one","team_id":"team-a","access_groups":["group-a"]}},{row}{}"}}}},{{"model_name":"vs-group","model_info":{{"id":"user-two","team_id":"team-b","access_groups":["group-b"]}},{row}{UNREACHABLE}"}}}}]}}"#,
        user_host.address
    ));
    let data = map(r#"{"model":"vs-group","vector_store_id":"vs_a","file_id":"file-1"}"#);
    let answer = user_config_router(&state, Some(caller))
        .route("avector_store_file_create", config, data, None)
        .await;
    assert_eq!(answer.is_ok(), served);
    assert_eq!(user_host.finish().is_ok(), served);
}

// a generic call selects under the caller too: each team sees only its own row, and a key granted one access group only that group's row
#[rstest]
#[case::team_a(key(r#"{"team_id":"team-a"}"#), true)]
#[case::team_b(key(r#"{"team_id":"team-b"}"#), false)]
#[case::group_a(key(r#"{"models":["group-a"]}"#), true)]
#[case::group_b(key(r#"{"models":["group-b"]}"#), false)]
#[tokio::test]
async fn a_generic_call_selects_the_user_row_the_caller_may_use(
    #[case] caller: Arc<UserAPIKeyAuth>,
    #[case] first_row: bool,
) {
    let first = serving("application/json", GEMINI_ANSWER);
    let second = serving("application/json", GEMINI_ANSWER);
    let state = proxy(UNREACHABLE);
    let row = |id: &str, owner: &str, group: &str, address: &str| {
        format!(
            r#"{{"model_name":"client-model","model_info":{{"id":"{id}","team_id":"{owner}","access_groups":["{group}"]}},"litellm_params":{{"model":"gemini/gemini-2.0-flash","api_key":"user-key","api_base":"http://{address}"}}}}"#
        )
    };
    let config = json(&format!(
        r#"{{"num_retries":0,"model_list":[{},{}]}}"#,
        row("user-one", "team-a", "group-a", &first.address.to_string()),
        row("user-two", "team-b", "group-b", &second.address.to_string())
    ));
    let data =
        map(r#"{"model":"client-model","contents":[{"role":"user","parts":[{"text":"hi"}]}]}"#);
    user_config_router(&state, Some(caller))
        .route("agenerate_content", config, data, None)
        .await
        .unwrap();
    assert_eq!(first.finish().is_ok(), first_row);
    assert_eq!(second.finish().is_ok(), !first_row);
}

#[rstest]
#[case::ocr(
    "aocr",
    ("mistral/mistral-ocr-latest", "/v1"),
    r#"{"model":"client-model","document":{"type":"document_url","document_url":"https://example.org/a.pdf"}}"#,
    OCR,
    ("POST /v1/ocr ", "authorization: bearer user-key")
)]
#[case::list_skills(
    "alist_skills",
    ("anthropic/claude-sonnet-4-5", ""),
    r#"{"model":"client-model","custom_llm_provider":"anthropic"}"#,
    r#"{"data":[],"next_page":null,"has_more":false}"#,
    ("GET /v1/skills", "x-api-key: user-key")
)]
#[tokio::test]
async fn ocr_and_skills_use_the_user_deployments_credentials(
    #[case] route_type: &'static str,
    #[case] row: (&str, &str),
    #[case] data: &str,
    #[case] response: &str,
    #[case] expected: (&str, &str),
) {
    let upstream = serving("application/json", response);
    let state = proxy(UNREACHABLE);
    let (model, path) = row;
    let base = format!("http://{}{path}", upstream.address);
    let config = user_config("client-model", model, &base);
    let answer = user_config_router(&state, None)
        .route(route_type, config, map(data), None)
        .await
        .unwrap();
    let MessagesOutcome::Message { hidden, .. } = answer else {
        panic!("expected a full response");
    };
    assert_eq!(
        hidden.get("api_base").and_then(JsonValue::as_str),
        Some(base.as_str())
    );
    let sent = upstream.finish().unwrap();
    let (endpoint, credential) = expected;
    assert!(sent.line.starts_with(endpoint), "{}", sent.line);
    assert!(
        sent.head.to_ascii_lowercase().contains(credential),
        "{}",
        sent.head
    );
}

// the lookup runs on the deployment the router picked, so a warmed answer never reaches a caller no user row is open to
#[tokio::test]
async fn a_cached_answer_needs_a_row_the_caller_may_use() {
    let upstream = serving("application/json", ANSWER);
    let state = caching_proxy();
    let owned = |team: &str| {
        json(&format!(
            r#"{{"cache_responses":true,"model_list":[{{"model_name":"client-model","model_info":{{"id":"user-one","team_id":"{team}"}},"litellm_params":{{"model":"openai/gpt-4o","api_base":"http://{}/v1","api_key":"user-key"}}}}]}}"#,
            upstream.address
        ))
    };
    let router = user_config_router(&state, Some(key(r#"{"team_id":"team-a"}"#)));
    router
        .route(
            "acompletion",
            owned("team-a"),
            chat("client-model", false),
            None,
        )
        .await
        .unwrap();
    state.shared.cache_writes.wait_idle().await;
    let refused = router
        .route(
            "acompletion",
            owned("team-b"),
            chat("client-model", false),
            None,
        )
        .await;
    let (status, message) = call_failure(refused);
    assert_ne!(status, 200_u16, "{message}");
    upstream.finish().unwrap();
}

#[rstest]
#[case::text_completion(
    "atext_completion",
    "openai/gpt-3.5-turbo-instruct",
    r#"{"model":"client-model","prompt":"hi"}"#,
    ("application/json", TEXT_ANSWER),
    "POST /v1/completions HTTP/1.1"
)]
// team-row is the id of the proxy's team-a row, which a caller without the team may not name, but the user router's group of that name is open
#[case::embedding(
    "aembedding",
    "openai/text-embedding-3-small",
    r#"{"model":"team-row","input":"hi"}"#,
    ("application/json", EMBEDDING_ANSWER),
    "POST /v1/embeddings HTTP/1.1"
)]
#[case::image_generation(
    "aimage_generation",
    "openai/dall-e-3",
    r#"{"model":"client-model","prompt":"a cat"}"#,
    ("application/json", IMAGE_ANSWER),
    "POST /v1/images/generations HTTP/1.1"
)]
#[tokio::test]
async fn a_single_call_reaches_the_user_row(
    #[case] route_type: &'static str,
    #[case] model: &str,
    #[case] data: &str,
    #[case] reply_with: (&str, &str),
    #[case] line: &str,
) {
    let (content_type, reply_body) = reply_with;
    let upstream = serving(content_type, reply_body);
    let state = proxy(UNREACHABLE);
    let base = format!("http://{}/v1", upstream.address);
    let request = map(data);
    let name = request.get("model").and_then(JsonValue::as_str).unwrap();
    let config = user_config(name, model, &base);
    user_config_router(&state, None)
        .route(route_type, config, request, None)
        .await
        .unwrap();
    let taken = upstream.finish().unwrap();
    assert_eq!(taken.line, line);
    let head = taken.head.to_lowercase();
    assert!(head.contains("authorization: bearer user-key"), "{head}");
}

#[tokio::test]
async fn a_speech_answer_lands_in_the_media_the_route_registered() {
    let upstream = serving("audio/mpeg", "ID3");
    let state = proxy(UNREACHABLE);
    let base = format!("http://{}/v1", upstream.address);
    let config = user_config("client-model", "openai/tts-1", &base);
    let calls = router_calls(&state).unwrap();
    let held = calls
        .audio
        .handoff
        .register(None, &JsonObject::new(), None)
        .unwrap();
    let data = map(&format!(
        r#"{{"model":"client-model","input":"hi","voice":"alloy","{MEDIA_KEY}":"{}"}}"#,
        held.id
    ));
    user_config_router(&state, None)
        .route(SPEECH, config, data, None)
        .await
        .unwrap();
    let slot = &held.media.speech;
    slot.lock().unwrap().take().unwrap();
    let taken = upstream.finish().unwrap();
    assert_eq!(taken.line, "POST /v1/audio/speech HTTP/1.1");
    let headers = taken.head.to_lowercase();
    assert!(
        headers.contains("authorization: bearer user-key"),
        "{headers}"
    );
    // the user router's copy goes with the call, and the route's own entry stays until it drops its registration
    calls.audio.handoff.get(&held.id).unwrap();
}

#[tokio::test]
async fn a_transcription_reads_the_upload_the_route_registered() {
    let upstream = serving("application/json", r#"{"text":"hello"}"#);
    let state = proxy(UNREACHABLE);
    let base = format!("http://{}/v1", upstream.address);
    let config = user_config("client-model", "openai/whisper-1", &base);
    let calls = router_calls(&state).unwrap();
    let upload = ProcessedAudioFile {
        file_content: b"RIFF".to_vec(),
        filename: String::from("clip.wav"),
        content_type: String::from("audio/wav"),
    };
    let held = calls
        .audio
        .handoff
        .register(Some(upload), &JsonObject::new(), None)
        .unwrap();
    let data = map(&format!(
        r#"{{"model":"client-model","file":"{}"}}"#,
        held.id
    ));
    user_config_router(&state, None)
        .route(TRANSCRIPTION, config, data, None)
        .await
        .unwrap();
    let taken = upstream.finish().unwrap();
    assert_eq!(taken.line, "POST /v1/audio/transcriptions HTTP/1.1");
    assert!(taken.body.contains("clip.wav"), "{}", taken.body);
}

#[rstest]
#[case::os_environ(
    r#"{"model_list":[{"model_name":"proxy-model","litellm_params":{"model":"openai/gpt-4o","api_key":"os.environ/OPENAI_API_KEY"}}]}"#,
    None
)]
#[case::not_an_object(r#"["model_list"]"#, Some("user_config"))]
// a multipart form field, as the image edit and transcription routes read user_config, is always text
#[case::form_text(r#""{\"model_list\":[]}""#, Some("user_config"))]
#[tokio::test]
async fn refuse_an_invalid_user_config(#[case] config: &str, #[case] param: Option<&str>) {
    let upstream = serving("application/json", ANSWER);
    let state = proxy(&upstream.address.to_string());
    let answer = user_config_router(&state, None)
        .route(
            "acompletion",
            json(config),
            chat("proxy-model", false),
            None,
        )
        .await;
    let Err(MessagesCallError::Call(failure)) = answer else {
        panic!("the refusal is not a call failure");
    };
    assert_eq!(failure.status, Some(400_u16));
    assert_eq!(failure.param.as_deref(), param);
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[test]
fn refuse_a_build_failure_with_500_and_no_param() {
    let answer = refused(UserConfigRefusal::Build(String::from("no calls")));
    let MessagesCallError::Call(failure) = answer else {
        panic!("the refusal is not a call failure");
    };
    assert_eq!(failure.status, Some(500_u16));
    assert_eq!(failure.param, None);
    assert!(failure.message.contains("no calls"), "{}", failure.message);
}

#[rstest]
#[case::responses(
    "aresponses",
    "openai/gpt-4o",
    r#"{"model":"user-model","input":"hi"}"#
)]
#[case::ocr("aocr", "mistral/mistral-ocr-latest", r#"{"model":"user-model","document":{"type":"document_url","document_url":"https://example.org/a.pdf"}}"#)]
#[case::skills(
    "alist_skills",
    "anthropic/claude-sonnet-4-5",
    r#"{"model":"user-model","custom_llm_provider":"anthropic"}"#
)]
#[tokio::test]
async fn refuse_a_destination_before_loading_proxy_credentials(
    #[case] route: &'static str,
    #[case] model: &str,
    #[case] data: &str,
) {
    let upstream = serving("application/json", ANSWER);
    let environment = BTreeMap::from([
        ("MISTRAL_API_KEY".to_owned(), "proxy-mistral".to_owned()),
        ("ANTHROPIC_API_KEY".to_owned(), "proxy-anthropic".to_owned()),
    ]);
    let state = state_from("model_list: []", &environment);
    let base = format!("http://{}/v1", upstream.address);
    let mut config = user_config("user-model", model, &base);
    if route != "aresponses" {
        config["model_list"][0]["litellm_params"]
            .as_object_mut()
            .unwrap()
            .remove("api_key");
    }
    let answer = user_config_router(&state, None)
        .route(route, config, map(data), None)
        .await;
    let Err(MessagesCallError::Call(failure)) = answer else {
        panic!("expected a destination refusal");
    };
    assert_eq!(failure.status, Some(400_u16));
    assert_eq!(failure.param.as_deref(), Some("api_base"));
    assert_eq!(
        failure.message,
        "user_config cannot set a destination through api_base"
    );
    assert!(matches!(upstream.finish(), Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn refuse_an_os_environ_value_with_the_health_route_message() {
    let state = proxy(UNREACHABLE);
    let config = json(
        r#"{"model_list":[{"model_name":"user-model","litellm_params":{"model":"openai/gpt-4o","api_key":"os.environ/OPENAI_API_KEY"}}]}"#,
    );
    let answer = user_config_router(&state, None)
        .route(
            "aresponses",
            config,
            map(r#"{"model":"user-model","input":"hi"}"#),
            None,
        )
        .await;
    let (status, message) = call_failure(answer);
    assert_eq!(status, 400_u16);
    assert_eq!(
        message,
        "Environment variable references are not permitted in request parameters."
    );
}

#[tokio::test]
async fn streamed_mock_caches_the_prompt_usage_only_after_exhaustion() {
    let state = caching_proxy();
    let config = json(
        r#"{"cache_responses":true,"num_retries":0,"model_list":[{"model_name":"client-model","litellm_params":{"model":"openai/gpt-4o","api_key":"user-key","mock_response":"hello"}}]}"#,
    );
    let router = user_config_router(&state, None);
    let call = |stream| {
        router.route(
            "acompletion",
            config.clone(),
            chat("client-model", stream),
            None,
        )
    };
    let mut cancelled = fresh_stream(call(true).await.unwrap());
    cancelled.next().await.unwrap().unwrap();
    drop(cancelled);
    state.shared.cache_writes.wait_idle().await;
    let fresh = fresh_stream(call(true).await.unwrap());
    let chunks: Vec<_> = fresh.collect().await;
    assert!(chunks.iter().all(Result::is_ok));
    state.shared.cache_writes.wait_idle().await;
    let hit = call(false).await.unwrap();
    let MessagesOutcome::Message { body, hidden } = hit else {
        panic!("expected the assembled mock");
    };
    assert_eq!(hidden.get("cache_hit"), Some(&JsonValue::Bool(true)));
    assert!(body["usage"]["prompt_tokens"].as_u64().unwrap() > 0);
}

fn fresh_stream(answer: MessagesOutcome) -> ItemStream {
    let MessagesOutcome::Stream { source, hidden } = answer else {
        panic!("expected a fresh stream");
    };
    assert_ne!(hidden.get("cache_hit"), Some(&JsonValue::Bool(true)));
    source.items
}

fn caching_proxy() -> Arc<ServerState> {
    let state = proxy(UNREACHABLE);
    *state.shared.response_cache.held.write().unwrap() = Some(LiveCache {
        cache: memory_cache(),
        redis: RedisOverrides::default(),
    });
    state
}

#[tokio::test]
async fn a_failed_stream_does_not_cache_partial_content() {
    let broken = CHAT_STREAM.replace(
        "data: [DONE]",
        r#"data: {"error":{"message":"broken stream","code":500}}"#,
    );
    let headers = [("content-type", "text/event-stream")];
    let upstream = serve_each(vec![
        reply("200 OK", &headers, &broken),
        reply("200 OK", &headers, CHAT_STREAM),
    ])
    .unwrap();
    let state = caching_proxy();
    let base = format!("http://{}/v1", upstream.address);
    let mut config = user_config("client-model", "openai/gpt-4o", &base);
    config["cache_responses"] = JsonValue::Bool(true);
    config["num_retries"] = JsonValue::from(0_u32);
    let router = user_config_router(&state, None);
    let call = || {
        router.route(
            "acompletion",
            config.clone(),
            chat("client-model", true),
            None,
        )
    };
    let mut first = fresh_stream(call().await.unwrap());
    first.next().await.unwrap().unwrap();
    assert!(first.any(|item| async move { item.is_err() }).await);
    state.shared.cache_writes.wait_idle().await;
    let second = fresh_stream(call().await.unwrap());
    assert!(second.all(|item| async move { item.is_ok() }).await);
    assert_eq!(upstream.finish().unwrap().len(), 2_usize);
}
