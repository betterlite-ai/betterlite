#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::video_router_calls::route::VideoRouteView as _;
use betterlite_core::api::video_router_calls::types::VideoCallKind;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::openai_video_identifiers::ids::{
    encode_character_id, encode_video_id_with_provider,
};
use rstest::rstest;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{VideoRuntime, VideoRuntimeError};
use crate::api::video_content_remix_routes::tests::captured;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_calls::router_calls;
use crate::app::inference::router_completion::RouterPortError;
use crate::routes::tests::{executor_and_shared, state_for};
use crate::server::application;
use crate::state::ServerState;

fn config(base: &str, name: &str, defaults: &str) -> Config {
    let source = format!(
        "general_settings: {{master_key: oracle-master{defaults}}}
router_settings: {{num_retries: 0}}
model_list:
  - model_name: {name}
    litellm_params: {{model: openai/sora-2, api_key: cinema-key, api_base: '{base}'}}
    model_info: {{id: fixed}}"
    );
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap()
}

async fn boot(config: &Config) -> (Router, Arc<ServerState>) {
    let (chat, shared) = executor_and_shared(config, BTreeMap::new(), None);
    assert!(
        shared
            .router
            .install_from_config(config, false, RouterConstruction::default())
            .unwrap()
    );
    application(config, chat, Arc::new(shared), &TaskTracker::new())
        .await
        .unwrap()
}

#[tokio::test]
async fn runtime_assembly() {
    let source = config("http://localhost", "cinema", "");
    let absent = state_for(&source);
    assert!(VideoRuntime::build(&absent).unwrap().is_none());
    assert!(absent.shared.router_calls.get().is_none());
    let (_app, state) = boot(&source).await;
    let runtime = VideoRuntime::build(&state).unwrap().unwrap();
    let shared = router_calls(&state).unwrap();
    assert!(Arc::ptr_eq(&runtime.generic, &shared.generic));
    assert!(runtime.view.model_names_has("cinema"));
    assert_eq!(runtime.resolve("fixed").unwrap().as_deref(), Some("cinema"));
}

#[tokio::test]
async fn shared_view_reload() {
    let (_app, state) = boot(&config("http://localhost", "first", "")).await;
    let runtime = VideoRuntime::build(&state).unwrap().unwrap();
    assert!(runtime.view.is_recognized_model("first"));
    let (_other, replacement) = boot(&config("http://localhost", "second", "")).await;
    let current = state.shared.router.get().unwrap();
    *current.catalog.write().unwrap() = replacement.shared.router.get().unwrap().catalog_snapshot();
    assert!(!runtime.view.model_names_has("first"));
    assert!(runtime.view.model_names_has("second"));
    assert_eq!(runtime.resolve("fixed").unwrap().as_deref(), Some("second"));
}

#[tokio::test]
async fn router_failure() {
    let source = config("http://localhost", "cinema", "");
    let mut state = state_for(&source);
    Arc::get_mut(&mut state).unwrap().token_limits = None;
    assert!(
        state
            .shared
            .router
            .install_from_config(&source, false, RouterConstruction::default())
            .unwrap()
    );
    let Err(VideoRuntimeError::Router(error)) = VideoRuntime::build(&state) else {
        panic!("video setup lost the router construction failure");
    };
    assert!(matches!(
        *error,
        RouterCallsError::Completion(RouterPortError::MissingTokenLimits)
    ));
    assert!(state.shared.router_calls.get().is_none());
}

const JOB: &str =
    r#"{"id":"video_out","object":"video","status":"queued","model":"sora-2","seconds":"4"}"#;
const CHARACTER: &str = r#"{"id":"char_a","object":"character","created_at":12,"name":"Sky"}"#;

fn upload(kind: VideoCallKind) -> String {
    let text = |name: &str, value: &str| {
        format!("--part\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
    };
    let (first, second) = if kind == VideoCallKind::CreateCharacter {
        (text("name", "Sky"), text("target_model_names", "cinema"))
    } else {
        (text("model", "cinema"), text("prompt", "lighten"))
    };
    let file = if kind == VideoCallKind::Generation {
        "input_reference\"; filename=\"sky.png\"\r\nContent-Type: image/png"
    } else {
        "video\"; filename=\"sky.mp4\"\r\nContent-Type: video/mp4"
    };
    format!(
        "{first}{second}--part\r\nContent-Disposition: form-data; name=\"{file}\r\n\r\ncloudy\r\n--part--\r\n"
    )
}

fn payload(kind: VideoCallKind) -> (Method, String, String) {
    let video = encode_video_id_with_provider("video_a", "openai", Some("fixed"));
    let character = encode_character_id("char_a", "openai", Some("fixed"));
    match kind {
        VideoCallKind::Generation => (Method::POST, String::new(), upload(kind)),
        VideoCallKind::List => (Method::GET, "?limit=3".to_owned(), String::new()),
        VideoCallKind::Status => (Method::GET, format!("/{video}"), String::new()),
        VideoCallKind::Content => (Method::GET, format!("/{video}/content"), String::new()),
        VideoCallKind::Remix => (
            Method::POST,
            format!("/{video}/remix"),
            r#"{"prompt":"rain"}"#.to_owned(),
        ),
        VideoCallKind::CreateCharacter => (Method::POST, "/characters".to_owned(), upload(kind)),
        VideoCallKind::GetCharacter => (
            Method::GET,
            format!("/characters/{character}"),
            String::new(),
        ),
        VideoCallKind::Edit => (Method::POST, "/edits".to_owned(), upload(kind)),
        VideoCallKind::Extension => (
            Method::POST,
            "/extensions".to_owned(),
            format!(r#"{{"prompt":"rain","video":{{"id":"{video}"}},"seconds":"5"}}"#),
        ),
    }
}

fn request(kind: VideoCallKind) -> Request<Body> {
    let (method, path, body) = payload(kind);
    let mime = if body.starts_with("--part") {
        "multipart/form-data; boundary=part"
    } else {
        "application/json"
    };
    Request::builder()
        .method(method)
        .uri(format!("/v1/videos{path}"))
        .header("authorization", "Bearer oracle-master")
        .header("content-type", mime)
        .body(Body::from(body))
        .unwrap()
}

#[rstest]
#[case::generation(VideoCallKind::Generation, "POST /videos", JOB, "cloudy")]
#[case::list(
    VideoCallKind::List,
    "GET /videos",
    r#"{"object":"list","data":[],"has_more":false}"#,
    ""
)]
#[case::status(VideoCallKind::Status, "GET /videos/video_a", JOB, "")]
#[case::content(VideoCallKind::Content, "GET /videos/video_a/content", "frames", "")]
#[case::remix(VideoCallKind::Remix, "POST /videos/video_a/remix", JOB, "rain")]
#[case::create(
    VideoCallKind::CreateCharacter,
    "POST /videos/characters",
    CHARACTER,
    "cloudy"
)]
#[case::get(
    VideoCallKind::GetCharacter,
    "GET /videos/characters/char_a",
    CHARACTER,
    ""
)]
#[case::edit(VideoCallKind::Edit, "POST /videos/edits", JOB, "sky.mp4")]
#[case::extension(VideoCallKind::Extension, "POST /videos/extensions", JOB, "video_a")]
#[tokio::test]
async fn all_video_entries(
    #[case] kind: VideoCallKind,
    #[case] destination: &str,
    #[case] result: &str,
    #[case] contains: &str,
) {
    let answer = reply("200 OK", &[("content-type", "application/json")], result);
    let server = serve(answer, Duration::ZERO).unwrap();
    let base = format!("http://{}", server.address);
    let defaults = if kind == VideoCallKind::List {
        ", completion_model: cinema"
    } else {
        ""
    };
    let (app, state) = boot(&config(&base, "cinema", defaults)).await;
    let response = app.oneshot(request(kind)).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    check_counts(&state, 1);
    let sent = captured(server).await.unwrap();
    assert_eq!(sent.line, format!("{destination} HTTP/1.1"));
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer cinema-key")
    );
    if contains.is_empty() {
        assert!(sent.body.is_empty());
    } else {
        assert!(sent.body.contains(contains), "{}", sent.body);
    }
    if kind == VideoCallKind::Content {
        assert_eq!(bytes.as_ref(), b"frames");
    }
}

fn check_counts(state: &Arc<ServerState>, successes: u64) {
    let calls = router_calls(state).unwrap();
    let counters = calls.completion.counters.lock().unwrap();
    let count = counters.get("openai/sora-2").unwrap();
    assert_eq!((count.total, count.success), (1, successes));
}

#[tokio::test]
async fn deployment_id() {
    let answer = reply("200 OK", &[("content-type", "application/json")], JOB);
    let server = serve(answer, Duration::ZERO).unwrap();
    let base = format!("http://{}", server.address);
    let (app, state) = boot(&config(&base, "cinema", "")).await;
    let input = Request::post("/videos")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(r#"{"model":"fixed","prompt":"sky"}"#))
        .unwrap();
    let response = app.oneshot(input).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    check_counts(&state, 1);
    let sent = captured(server).await.unwrap();
    assert_eq!(sent.line, "POST /videos HTTP/1.1");
    assert!(sent.body.contains("sky"));
}

#[tokio::test]
async fn remix_rejection() {
    let body = r#"{"error":{"type":"invalid_request_error","message":"invalid prompt"}}"#;
    let answer = reply(
        "400 Bad Request",
        &[("content-type", "application/json")],
        body,
    );
    let server = serve(answer, Duration::ZERO).unwrap();
    let base = format!("http://{}", server.address);
    let (app, state) = boot(&config(&base, "cinema", "")).await;
    let response = app.oneshot(request(VideoCallKind::Remix)).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bytes:?}");
    check_counts(&state, 0);
    let sent = captured(server).await.unwrap();
    assert_eq!(sent.line, "POST /videos/video_a/remix HTTP/1.1");
}

const STUDIO: &str = "veo-3.1-generate-preview";

fn studio_config(base: &str) -> Config {
    let source = format!(
        "general_settings: {{master_key: oracle-master}}
router_settings: {{num_retries: 0}}
model_list:
  - model_name: studio
    litellm_params: {{model: gemini/{STUDIO}, api_key: studio-key, api_base: '{base}'}}
    model_info: {{id: studio-1}}"
    );
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap()
}

#[tokio::test]
async fn studio_generation() {
    let reply_body = r#"{"name":"operations/scene1","done":false}"#;
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        reply_body,
    );
    let server = serve(answer, Duration::ZERO).unwrap();
    let base = format!("http://{}", server.address);
    let (app, _state) = boot(&studio_config(&base)).await;
    let body = r#"{"model":"studio","prompt":"sky","seconds":"8","size":"1280x720","custom_llm_provider":"openai"}"#;
    let request = Request::post("/videos")
        .header("authorization", "Bearer oracle-master")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let result: JsonValue = serde_json::from_slice(&bytes).unwrap();
    let id = encode_video_id_with_provider("operations/scene1", "gemini", Some(STUDIO));
    assert_eq!(result.get("id").unwrap(), id.as_str());
    let sent = captured(server).await.unwrap();
    assert_eq!(
        sent.line,
        format!("POST /v1beta/models/{STUDIO}:predictLongRunning HTTP/1.1")
    );
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("x-goog-api-key: studio-key")
    );
    let data: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(data.pointer("/instances/0/prompt").unwrap(), "sky");
    assert_eq!(data.pointer("/parameters/durationSeconds").unwrap(), 8_i32);
    assert_eq!(data.pointer("/parameters/aspectRatio").unwrap(), "16:9");
    assert_eq!(data.pointer("/parameters/resolution").unwrap(), "720p");
}

#[tokio::test]
async fn studio_poll() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"name":"operations/scene1","done":true}"#,
    );
    let server = serve(answer, Duration::ZERO).unwrap();
    let base = format!("http://{}", server.address);
    let (app, _state) = boot(&studio_config(&base)).await;
    let created = encode_video_id_with_provider("operations/scene1", "gemini", Some(STUDIO));
    let input = Request::get(format!("/videos/{created}"))
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(input).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let result: JsonValue = serde_json::from_slice(&bytes).unwrap();
    let id = encode_video_id_with_provider("operations/scene1", "gemini", None);
    assert_eq!(result.get("id").unwrap(), id.as_str());
    assert_eq!(result.get("status").unwrap(), "completed");
    let sent = captured(server).await.unwrap();
    assert_eq!(sent.line, "GET /v1beta/operations/scene1 HTTP/1.1");
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("x-goog-api-key: studio-key")
    );
}

#[tokio::test]
async fn studio_pending() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"name":"operations/scene1","done":false}"#,
    );
    let server = serve(answer, Duration::ZERO).unwrap();
    let base = format!("http://{}", server.address);
    let (app, _state) = boot(&studio_config(&base)).await;
    let id = encode_video_id_with_provider("operations/scene1", "gemini", Some(STUDIO));
    let input = Request::get(format!("/videos/{id}/content"))
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(input).await.unwrap();
    assert!(!response.status().is_success());
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let result: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert!(result.pointer("/error/type").is_some());
    let sent = captured(server).await.unwrap();
    assert_eq!(sent.line, "GET /v1beta/operations/scene1 HTTP/1.1");
}
