#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::api::video_content_remix_routes::tests::captured;
use crate::proxy_router::router::ProxyRouter;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::StatusCode;
use axum::http::{Request, request::Builder};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_core::api::video_router_calls::route::VideoRouteView as _;
use betterlite_core::api::video_router_calls::types::VideoCallKind;
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_video_identifiers::ids::{
    encode_character_id, encode_video_id_with_provider,
};
use betterlite_router_ports::proxy_router::parts::RouterParts;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::time::Duration;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::VideoRuntime;
use crate::app::inference::router_calls::router_calls;
use crate::routes::tests::executor_and_shared;
use crate::server::application;
use crate::state::ServerState;

#[derive(Clone, Copy)]
enum Deployment<'name> {
    OpenAi(&'name str),
    Studio,
}

fn config(base: &str, deployment: Deployment<'_>, defaults: &str) -> Config {
    let (name, model, key, id) = match deployment {
        Deployment::OpenAi(name) => (name, "openai/sora-2", "cinema-key", "fixed"),
        Deployment::Studio => (
            "studio",
            "gemini/veo-3.1-generate-preview",
            "studio-key",
            "studio-1",
        ),
    };
    let source = format!(
        "general_settings: {{master_key: oracle-master{defaults}}}
router_settings: {{num_retries: 0}}
model_list:
  - model_name: {name}
    litellm_params: {{model: {model}, api_key: {key}, api_base: '{base}'}}
    model_info: {{id: {id}}}"
    );
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap()
}

pub(crate) fn video_router(config: &Config) -> ProxyRouter {
    let mut parts = RouterParts::from_config(config, false, RouterConstruction::default());
    // Like lifespan::router_boot, install full model entries including their provider declarations.
    let providers = &config.sections.provider_resolution.deployments;
    for (row, provider) in parts.entries.iter_mut().zip(providers) {
        if let Some(name) = provider {
            row.litellm_params
                .insert("custom_llm_provider".to_owned(), Json::Text(name.clone()));
        }
    }
    let defaults = &config.sections.deployment_request_params.deployments;
    for (row, params) in parts.entries.iter_mut().zip(defaults) {
        if let Some(body) = &params.extra_body {
            row.litellm_params
                .insert("extra_body".to_owned(), body.clone());
        }
    }
    let azure = &config.sections.azure_credentials;
    for index in &azure.explicit_token_rows {
        let row = parts.entries.get_mut(*index).unwrap();
        let credentials = azure.deployments.get(*index).unwrap();
        for (name, value) in [
            ("client_id", &credentials.client_id),
            ("tenant_id", &credentials.tenant_id),
        ] {
            if let Some(text) = value {
                row.litellm_params
                    .insert(name.to_owned(), Json::Text(text.clone()));
            }
        }
        if let Some(token) = &credentials.azure_ad_token {
            row.litellm_params.insert(
                "azure_ad_token".to_owned(),
                Json::Text(token.expose_secret().to_owned()),
            );
        }
    }
    ProxyRouter::build(parts).unwrap()
}

async fn boot(config: &Config) -> (Router, Arc<ServerState>) {
    let (chat, shared) = executor_and_shared(config, BTreeMap::new(), None);
    assert!(shared.router.install(video_router(config)));
    application(config, chat, Arc::new(shared), &TaskTracker::new())
        .await
        .unwrap()
}

#[rstest]
#[case::edit(VideoCallKind::Edit, "old")]
#[case::rotation(VideoCallKind::Extension, "fixed")]
#[case::character_create(VideoCallKind::CreateCharacter, "old")]
#[case::character_get(VideoCallKind::GetCharacter, "fixed")]
#[tokio::test]
async fn shared_view_reload(#[case] kind: VideoCallKind, #[case] original_id: &str) {
    let result = if matches!(
        kind,
        VideoCallKind::CreateCharacter | VideoCallKind::GetCharacter
    ) {
        CHARACTER
    } else {
        JOB
    };
    let answer = reply("200 OK", &[("content-type", "application/json")], result);
    let stale = serve(answer.clone(), Duration::ZERO).unwrap();
    let next = serve(answer, Duration::ZERO).unwrap();
    let original = format!("http://{}", stale.address);
    let mut source = config(&original, Deployment::OpenAi("first"), "");
    let row = source.model_list.first_mut().unwrap();
    row.model_info.id = Some(original_id.to_owned());
    row.litellm_params.api_key = Some(SecretString::from("old-key"));
    if kind == VideoCallKind::GetCharacter {
        source.sections.provider_resolution.deployments = vec![Some("azure".to_owned())];
    }
    let (app, state) = boot(&source).await;
    let runtime = VideoRuntime::build(&state).unwrap().unwrap();
    assert!(runtime.view.is_recognized_model("first"));
    let base = format!("http://{}", next.address);
    let (_other, replacement) = boot(&config(&base, Deployment::OpenAi("cinema"), "")).await;
    let current = state.shared.router.get().unwrap();
    *current.catalog.write().unwrap() = replacement.shared.router.get().unwrap().catalog_snapshot();
    assert!(!runtime.view.model_names_has("first"));
    assert!(runtime.view.model_names_has("cinema"));
    assert_eq!(runtime.resolve("fixed").unwrap().as_deref(), Some("cinema"));
    let response = app.oneshot(request(kind)).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = captured(next).await.unwrap();
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer cinema-key")
    );
    assert!(matches!(
        captured(stale).await,
        Err(FixtureError::NoRequest)
    ));
}

const JOB: &str =
    r#"{"id":"video_out","object":"video","status":"queued","model":"sora-2","seconds":"4"}"#;
const CHARACTER: &str = r#"{"id":"char_a","object":"character","created_at":12,"name":"Sky"}"#;

fn upload(path: &str, fields: [(&str, &str); 2], file: (&str, &str, &str)) -> (Builder, Body) {
    let [first, second] = fields.map(|(name, value)| MultipartPart {
        name: name.to_owned(),
        file_name: None,
        content_type: None,
        data: value.as_bytes().to_vec(),
    });
    let (field, filename, mime) = file;
    let media = MultipartPart {
        name: field.to_owned(),
        file_name: Some(filename.to_owned()),
        content_type: Some(mime.to_owned()),
        data: b"cloudy".to_vec(),
    };
    let body = encode("part", &[first, second, media]).unwrap();
    let builder = Request::post(path).header("content-type", "multipart/form-data; boundary=part");
    (builder, Body::from(body))
}

fn request(kind: VideoCallKind) -> Request<Body> {
    let video = encode_video_id_with_provider("video_a", "openai", Some("fixed"));
    let character = encode_character_id("char_a", "openai", Some("fixed"));
    let prompt = [("model", "cinema"), ("prompt", "lighten")];
    let actor = [("name", "Sky"), ("target_model_names", "cinema")];
    let image = ("input_reference", "sky.png", "image/png");
    let clip = ("video", "sky.mp4", "video/mp4");
    let get = |path: &str| (Request::get(path), Body::empty());
    let json = |path: &str, body: String| {
        let post = Request::post(path).header("content-type", "application/json");
        (post, Body::from(body))
    };
    let (builder, body) = match kind {
        VideoCallKind::Generation => upload("/v1/videos", prompt, image),
        VideoCallKind::List => get("/v1/videos?limit=3"),
        VideoCallKind::Status => get(&format!("/v1/videos/{video}")),
        VideoCallKind::Content => get(&format!("/v1/videos/{video}/content")),
        VideoCallKind::Remix => json(
            &format!("/v1/videos/{video}/remix"),
            r#"{"prompt":"rain"}"#.to_owned(),
        ),
        VideoCallKind::CreateCharacter => upload("/v1/videos/characters", actor, clip),
        VideoCallKind::GetCharacter => get(&format!("/v1/videos/characters/{character}")),
        VideoCallKind::Edit => upload("/v1/videos/edits", prompt, clip),
        VideoCallKind::Extension => json(
            "/v1/videos/extensions",
            format!(r#"{{"prompt":"rain","video":{{"id":"{video}"}},"seconds":"5"}}"#),
        ),
    };
    builder
        .header("authorization", "Bearer oracle-master")
        .body(body)
        .unwrap()
}

fn check_counts(state: &Arc<ServerState>, successes: u64) {
    let calls = router_calls(state).unwrap();
    let counters = calls.completion.counters.lock().unwrap();
    let count = counters.get("openai/sora-2").unwrap();
    assert_eq!((count.total, count.success), (1, successes));
}

mod runtime_assembly {
    use async_trait::async_trait;
    use axum::Router;
    use axum::body::to_bytes;
    use axum::http::StatusCode;
    use betterlite_config::sections::settings::JsonValue;
    use betterlite_core::api::video_router_calls::route::VideoRouteView as _;
    use betterlite_core::api::video_router_calls::types::{
        VideoCallArgs, VideoCallKind, VideoReply,
    };
    use betterlite_error::error::ErrorClass;
    use betterlite_http_fixture::error::FixtureError;
    use betterlite_http_fixture::reply::reply;
    use betterlite_http_fixture::server::serve;
    use betterlite_models::decisions::Json;
    use betterlite_sdk::call_wrapper::error::plain_error;
    use betterlite_sdk::router_video::executor::VideoEntry;
    use rstest::rstest;
    use std::sync::Arc;
    use std::time::Duration;
    use tower::ServiceExt as _;

    use super::{CHARACTER, Deployment, JOB, VideoRuntime, boot, config, request, router_calls};
    use crate::api::video_content_remix_routes::tests::captured;
    use crate::proxy_logging::state::callbacks::install_hooks_service;
    use crate::proxy_logging::testing::RecordingProxyHooks;
    use crate::routes::tests::{router, state_for};
    use betterlite_sdk::router_call_contract::{GenericCallExecutor as _, GenericRequest};
    use betterlite_sdk::router_video::executor::VideoCallExecutor;

    struct Standalone;

    #[async_trait]
    impl VideoEntry for Standalone {
        async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, ErrorClass> {
            assert_eq!(args.fields["video_id"], "video_1");
            Err(plain_error("standalone lookup failed"))
        }
    }

    #[tokio::test]
    async fn standalone_lookup() {
        let entry = VideoCallExecutor {
            kind: VideoCallKind::Status,
            entry: Arc::new(Standalone),
        };
        let request = GenericRequest {
            call_type: VideoCallKind::Status.name().to_owned(),
            args: [("video_id".to_owned(), Json::Text("video_1".to_owned()))]
                .into_iter()
                .collect(),
            caller: None,
            logging: None,
        };
        let Err(failure) = entry.call(request).await else {
            panic!("expected standalone SDK failure");
        };
        assert_eq!(failure.class(), plain_error("standalone lookup failed"));
    }

    #[rstest]
    #[case::create(VideoCallKind::Generation, JOB)]
    #[case::remix(VideoCallKind::Remix, JOB)]
    #[case::character(VideoCallKind::CreateCharacter, CHARACTER)]
    #[case::edit(VideoCallKind::Edit, JOB)]
    #[tokio::test]
    async fn shared_router(#[case] kind: VideoCallKind, #[case] body: &str) {
        let answer = reply("200 OK", &[("content-type", "application/json")], body);
        let provider = serve(answer, Duration::ZERO).unwrap();
        let base = format!("http://{}", provider.address);
        let source = config(&base, Deployment::OpenAi("cinema"), "");
        let (app, state) = boot(&source).await;
        let runtime = VideoRuntime::build(&state).unwrap().unwrap();
        let shared = router_calls(&state).unwrap();
        assert!(Arc::ptr_eq(&runtime.generic, &shared.generic));
        assert!(runtime.view.model_names_has("cinema"));
        assert_eq!(runtime.resolve("fixed").unwrap().as_deref(), Some("cinema"));
        let hooks = Arc::new(RecordingProxyHooks::default());
        install_hooks_service(
            &state.shared.proxy_logging,
            Arc::<RecordingProxyHooks>::clone(&hooks),
        );
        let response = app.oneshot(request(kind)).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(hooks.calls().pre_calls, 1);
        captured(provider).await.unwrap();
    }

    #[rstest]
    #[case::edit(VideoCallKind::Edit, "/videos/edits")]
    #[case::extension(VideoCallKind::Extension, "/videos/extensions")]
    #[case::character(VideoCallKind::CreateCharacter, "/videos/characters")]
    #[case::lookup(VideoCallKind::GetCharacter, "/videos/characters/")]
    #[tokio::test]
    async fn edit_without_router(#[case] kind: VideoCallKind, #[case] path: &str) {
        let provider = serve(reply("200 OK", &[], JOB), Duration::ZERO).unwrap();
        let base = format!("http://{}", provider.address);
        let source = config(
            &base,
            Deployment::OpenAi("cinema"),
            ", completion_model: cinema",
        );
        let state = state_for(&source);
        assert!(VideoRuntime::build(&state).unwrap().is_none());
        assert!(state.shared.router_calls.get().is_none());
        let app = router(Arc::clone(&state), Router::new(), Router::new());
        let response = app.oneshot(request(kind)).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        let result: JsonValue = serde_json::from_slice(&bytes).unwrap();
        let message = result.pointer("/error/message").unwrap().as_str().unwrap();
        assert!(message.contains(path), "{message}");
        assert_eq!(
            result.pointer("/error/type").unwrap(),
            "invalid_request_error"
        );
        assert_eq!(result.pointer("/error/code").unwrap(), "400");
        assert_eq!(result.pointer("/error/param").unwrap(), &JsonValue::Null);
        assert!(state.shared.router.get().is_none());
        assert!(matches!(
            captured(provider).await,
            Err(FixtureError::NoRequest)
        ));
    }
}

#[path = "tests/router_failure/tests.rs"]
mod router_failure;

#[path = "tests/studio_tls/tests.rs"]
mod studio_tls;

#[path = "tests/studio_artifact/tests.rs"]
mod studio_artifact;

mod all_video_entries {
    use super::studio_artifact;
    use super::studio_tls::{content_tls, tls_request};

    use axum::body::{Body, to_bytes};
    use axum::http::{Request, StatusCode};
    use axum::response::Response;
    use betterlite_config::sections::settings::JsonValue;
    use betterlite_core::api::video_router_calls::types::VideoCallKind;
    use betterlite_http_fixture::error::FixtureError;
    use betterlite_http_fixture::reply::reply;
    use betterlite_http_fixture::server::Serving;
    use betterlite_http_fixture::server::{serve, serve_each};
    use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
    use betterlite_vertex::studio_veo_request::error::StudioVeoError;
    use rstest::rstest;
    use std::time::Duration;
    use tower::ServiceExt as _;

    use super::{CHARACTER, Deployment, JOB, boot, check_counts, config, request, upload};
    use crate::api::video_content_remix_routes::tests::captured;

    #[rstest]
    #[case::generation(VideoCallKind::Generation, "POST /videos", JOB, "input_reference.png")]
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
        "sky.mp4"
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
    async fn openai(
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
        let (app, state) = boot(&config(&base, Deployment::OpenAi("cinema"), defaults)).await;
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
        if matches!(
            kind,
            VideoCallKind::Generation | VideoCallKind::Edit | VideoCallKind::CreateCharacter
        ) {
            assert!(sent.body.contains("\r\n\r\ncloudy\r\n"));
        }
        if kind == VideoCallKind::Content {
            assert_eq!(bytes.as_ref(), b"frames");
        }
    }

    #[tokio::test]
    async fn deployment_id() {
        let answer = reply("200 OK", &[("content-type", "application/json")], JOB);
        let server = serve(answer, Duration::ZERO).unwrap();
        let base = format!("http://{}", server.address);
        let (app, state) = boot(&config(&base, Deployment::OpenAi("cinema"), "")).await;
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
    async fn job_reply_tail() {
        let answer = reply("200 OK", &[("content-type", "application/json")], JOB);
        let server = serve(answer, Duration::ZERO).unwrap();
        let base = format!("http://{}", server.address);
        let (app, _state) = boot(&config(&base, Deployment::OpenAi("cinema"), "")).await;
        let mut call = request(VideoCallKind::Generation);
        call.headers_mut()
            .insert("x-litellm-call-id", "video-reply".parse().unwrap());
        let response = app.oneshot(call).await.unwrap();
        let (parts, stream) = response.into_parts();
        assert_eq!(parts.status, StatusCode::OK);
        assert_eq!(parts.headers.get("x-litellm-model-id").unwrap(), "fixed");
        assert_eq!(
            parts.headers.get("x-litellm-call-id").unwrap(),
            "video-reply"
        );
        assert_eq!(
            parts.headers.get("x-litellm-attempted-retries").unwrap(),
            "0"
        );
        assert_eq!(
            parts.headers.get("x-litellm-attempted-fallbacks").unwrap(),
            "0"
        );
        let bytes = to_bytes(stream, 8192).await.unwrap();
        let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["model"], "cinema");
        assert_eq!(
            body["id"],
            encode_video_id_with_provider("video_out", "openai", Some("sora-2"))
        );
        assert!(body.get("_hidden_params").is_none());
        captured(server).await.unwrap();
    }

    #[rstest]
    #[case::first(0, false)]
    #[case::second(1, false)]
    #[case::provider_reload(1, true)]
    #[tokio::test]
    async fn character_declaration(#[case] index: usize, #[case] reload: bool) {
        let answer = reply("200 OK", &[("content-type", "application/json")], CHARACTER);
        let server = serve(answer, Duration::ZERO).unwrap();
        let base = format!("http://{}", server.address);
        let mut source = config(&base, Deployment::OpenAi("cinema"), "");
        let mut spare = source.model_list.first().unwrap().clone();
        spare.model_info.id = Some("spare".to_owned());
        spare.model_name = "spare".to_owned();
        source.model_list.insert(1_usize.abs_diff(index), spare);
        let mut providers = vec![None; 2];
        let initial = if reload { "openai" } else { "azure" };
        *providers.get_mut(index).unwrap() = Some(initial.to_owned());
        source.sections.provider_resolution.deployments = providers;
        let (app, state) = boot(&source).await;
        if reload {
            let declarations = &mut source.sections.provider_resolution.deployments;
            *declarations.get_mut(index).unwrap() = Some("azure".to_owned());
            let (_other, replacement) = boot(&source).await;
            let current = state.shared.router.get().unwrap();
            *current.catalog.write().unwrap() =
                replacement.shared.router.get().unwrap().catalog_snapshot();
        }
        let response = app
            .oneshot(request(VideoCallKind::CreateCharacter))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let sent = captured(server).await.unwrap();
        assert_eq!(sent.line, "POST /openai/v1/videos/characters HTTP/1.1");
        assert!(
            sent.head
                .to_ascii_lowercase()
                .contains("api-key: cinema-key")
        );
    }

    #[rstest]
    #[case::character(
        VideoCallKind::CreateCharacter,
        CHARACTER,
        "/videos/characters",
        "sky.mp4"
    )]
    #[case::generation(VideoCallKind::Generation, JOB, "/videos", "input_reference.png")]
    #[tokio::test]
    async fn retry_reuses_request(
        #[case] kind: VideoCallKind,
        #[case] body: &str,
        #[case] path: &str,
        #[case] filename: &str,
    ) {
        let failed = reply(
            "500 Internal Server Error",
            &[("content-type", "application/json")],
            r#"{"error":{"message":"retry video"}}"#,
        );
        let answer = reply("200 OK", &[("content-type", "application/json")], body);
        let server = serve_each(vec![failed, answer]).unwrap();
        let base = format!("http://{}", server.address);
        let mut source = config(&base, Deployment::OpenAi("cinema"), "");
        source.router_settings.num_retries = Some(1);
        let (app, _state) = boot(&source).await;
        let response = app.oneshot(request(kind)).await.unwrap();
        assert_eq!(response.headers()["x-litellm-attempted-retries"], "1");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{bytes:?}");
        let calls = tokio::task::spawn_blocking(move || server.finish())
            .await
            .unwrap()
            .unwrap();
        let [first, retried] = calls.as_slice() else {
            panic!("expected exactly two provider attempts");
        };
        assert_eq!(first.line, format!("POST {path} HTTP/1.1"));
        assert_eq!(retried.line, first.line);
        assert!(
            retried
                .head
                .to_ascii_lowercase()
                .contains("authorization: bearer cinema-key")
        );
        assert!(retried.body.contains(&format!("filename=\"{filename}\"")));
    }

    #[rstest]
    #[case::private(false, Some(false))]
    #[case::verified(true, Some(true))]
    #[case::reloaded(false, Some(true))]
    #[case::tightened(true, Some(false))]
    #[tokio::test]
    async fn studio_tls_policy(#[case] verify: bool, #[case] initial: Option<bool>) {
        let response = tls_request(verify, initial).await;
        assert_eq!(response.status().is_success(), !verify);
    }

    #[rstest]
    #[case::operation(false)]
    #[case::artifact(true)]
    #[tokio::test]
    async fn studio_content_tls(#[case] artifact: bool) {
        content_tls(artifact).await;
    }

    const STUDIO: &str = "veo-3.1-generate-preview";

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
        let (app, _state) = boot(&config(&base, Deployment::Studio, "")).await;
        let body = r#"{"model":"studio","prompt":"sky","seconds":"8","size":"1280x720","custom_llm_provider":"openai"}"#;
        let response = app.oneshot(studio_request(body.to_owned())).await.unwrap();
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

    fn studio_lookup(id: &str, suffix: &str) -> Request<Body> {
        Request::get(format!("/videos/{id}{suffix}"))
            .header("authorization", "Bearer oracle-master")
            .body(Body::empty())
            .unwrap()
    }

    async fn studio_get(id: &str, suffix: &str, body: &str, status: &str) -> Response {
        let answer = reply(status, &[("content-type", "application/json")], body);
        let server = serve(answer, Duration::from_millis(150)).unwrap();
        let base = format!("http://{}", server.address);
        let mut source = config(&base, Deployment::Studio, "");
        source
            .model_list
            .first_mut()
            .unwrap()
            .litellm_params
            .timeout = Some(0.05);
        let (app, _state) = boot(&source).await;
        let response = app.oneshot(studio_lookup(id, suffix)).await.unwrap();
        let sent = captured(server).await.unwrap();
        assert_eq!(sent.line, "GET /v1beta/operations/scene1 HTTP/1.1");
        assert!(
            sent.head
                .to_ascii_lowercase()
                .contains("x-goog-api-key: studio-key")
        );
        response
    }

    #[tokio::test]
    async fn studio_poll() {
        let created = encode_video_id_with_provider("operations/scene1", "gemini", Some(STUDIO));
        let body = r#"{"name":"operations/scene1","done":true}"#;
        let response = studio_get(&created, "", body, "200 OK").await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{bytes:?}");
        let result: JsonValue = serde_json::from_slice(&bytes).unwrap();
        let id = encode_video_id_with_provider("operations/scene1", "gemini", None);
        assert_eq!(result.get("id").unwrap(), id.as_str());
        assert_eq!(result.get("status").unwrap(), "completed");
    }

    #[rstest]
    #[case::foreign_origin(false)]
    #[case::same_origin(true)]
    #[tokio::test]
    async fn studio_content(#[case] same_origin: bool) {
        let id = encode_video_id_with_provider("operations/scene1", "gemini", Some(STUDIO));
        let input = studio_lookup(&id, "/content");
        let (response, artifact) = studio_artifact::fetch(input, same_origin).await;
        assert_eq!(response.status(), StatusCode::OK);
        let headers = response.headers();
        assert_eq!(headers.get("content-type").unwrap(), "video/mp4");
        let disposition = format!("attachment; filename=video_{id}.mp4");
        assert_eq!(
            headers.get("content-disposition").unwrap(),
            disposition.as_str()
        );
        assert!(!headers.contains_key("x-litellm-call-id"));
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        assert_eq!(bytes.as_ref(), b"a\0b");
        studio_artifact::check_headers(&artifact, same_origin);
    }

    async fn check_error(response: Response, status: StatusCode, kind: &str) -> JsonValue {
        let actual = response.status();
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        assert_eq!(actual, status, "{bytes:?}");
        let result: JsonValue = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result.pointer("/error/type").unwrap(), kind);
        assert_eq!(result.pointer("/error/code").unwrap(), status.as_str());
        assert_eq!(result.pointer("/error/param").unwrap(), &JsonValue::Null);
        result
    }

    #[tokio::test]
    async fn studio_pending() {
        let artifact = serve(reply("200 OK", &[], "frames"), Duration::ZERO).unwrap();
        let body = format!(
            r#"{{
            "name":"operations/scene1","done":false,
            "response":{{"generateVideoResponse":{{"generatedSamples":[{{"video":{{"uri":"http://{}/pending.mp4"}}}}]}}}}
        }}"#,
            artifact.address
        );
        let id = encode_video_id_with_provider("operations/scene1", "gemini", Some(STUDIO));
        let response = studio_get(&id, "/content", &body, "200 OK").await;
        check_error(
            response,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_server_error",
        )
        .await;
        assert!(matches!(
            captured(artifact).await,
            Err(FixtureError::NoRequest)
        ));
    }

    #[tokio::test]
    async fn studio_missing_operation() {
        let id = encode_video_id_with_provider("operations/scene1", "gemini", Some(STUDIO));
        let body = r#"{"error":{"code":404,"message":"operation not found"}}"#;
        let response = studio_get(&id, "", body, "404 Not Found").await;
        check_error(response, StatusCode::NOT_FOUND, "invalid_request_error").await;
    }

    async fn studio_post(body: String, delay: Duration) -> (Response, Serving) {
        let answer = reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"name":"operations/scene1"}"#,
        );
        let server = serve(answer, delay).unwrap();
        let base = format!("http://{}", server.address);
        let mut source = config(
            &base,
            Deployment::Studio,
            ", dangerously_allow_mock_testing_request_params: true",
        );
        if !delay.is_zero() {
            source
                .model_list
                .first_mut()
                .unwrap()
                .litellm_params
                .timeout = Some(0.05);
        }
        let (app, _state) = boot(&source).await;
        (app.oneshot(studio_request(body)).await.unwrap(), server)
    }

    fn studio_request(body: String) -> Request<Body> {
        Request::post("/videos")
            .header("authorization", "Bearer oracle-master")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap()
    }

    #[tokio::test]
    async fn studio_generation_timeout() {
        let body = r#"{"model":"studio","prompt":"dusk"}"#;
        let (response, server) = studio_post(body.to_owned(), Duration::from_millis(250)).await;
        check_error(
            response,
            StatusCode::REQUEST_TIMEOUT,
            "invalid_request_error",
        )
        .await;
        assert!(
            captured(server)
                .await
                .unwrap()
                .line
                .contains(":predictLongRunning")
        );
    }

    #[rstest]
    #[case::explicit(r#""1080p""#, "1080p")]
    #[case::inferred("null", "720p")]
    #[tokio::test]
    async fn studio_options(#[case] resolution: &str, #[case] expected: &str) {
        let body = format!(
            r#"{{"model":"studio","prompt":"dusk","size":"1280x720","seconds":"4","image":{{"mimeType":"image/png","bytesBase64Encoded":"Y2xvdWR5"}},"negativePrompt":"haze","extra_body":{{"mock_response":"ignored","durationSeconds":8,"resolution":{resolution}}}}}"#
        );
        let (response, server) = studio_post(body, Duration::ZERO).await;
        assert_eq!(response.status(), StatusCode::OK);
        let sent = captured(server).await.unwrap();
        let data: JsonValue = serde_json::from_str(&sent.body).unwrap();
        assert_eq!(
            data.pointer("/instances/0/image/bytesBase64Encoded")
                .unwrap(),
            "Y2xvdWR5"
        );
        assert_eq!(data.pointer("/parameters/negativePrompt").unwrap(), "haze");
        assert_eq!(data.pointer("/parameters/resolution").unwrap(), expected);
        assert_eq!(data.pointer("/parameters/durationSeconds").unwrap(), 8_i32);
    }

    #[rstest]
    #[case::configured(
        r#"{"image":{"bytesBase64Encoded":"c3Vubnk=","mimeType":"image/png"}}"#,
        "c3Vubnk="
    )]
    #[case::null(r#"{"image":null}"#, "Y2xvdWR5")]
    #[tokio::test]
    async fn studio_upload(#[case] extra: &str, #[case] expected: &str) {
        let answer = reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"name":"operations/scene1"}"#,
        );
        let server = serve(answer, Duration::ZERO).unwrap();
        let base = format!("http://{}", server.address);
        let mut source = config(&base, Deployment::Studio, "");
        let defaults = &mut source.sections.deployment_request_params.deployments;
        defaults.first_mut().unwrap().extra_body = Some(serde_json::from_str(extra).unwrap());
        let (app, _state) = boot(&source).await;
        let (builder, body) = upload(
            "/v1/videos",
            [("model", "studio"), ("prompt", "sunny")],
            ("input_reference", "sky.png", "image/png"),
        );
        let call = builder
            .header("authorization", "Bearer oracle-master")
            .body(body)
            .unwrap();
        let response = app.oneshot(call).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let sent = captured(server).await.unwrap();
        let data: JsonValue = serde_json::from_str(&sent.body).unwrap();
        assert_eq!(
            data.pointer("/instances/0/image/bytesBase64Encoded")
                .unwrap(),
            expected
        );
    }

    #[tokio::test]
    async fn studio_mapped_headers() {
        let body = r#"{"model":"studio","prompt":"sky","extra_body":{"extra_headers":{"x-custom":"nested","x-priority":"nested","x-goog-api-key":"ignored"}},"extra_headers":{"x-priority":"top"}}"#;
        let (response, server) = studio_post(body.to_owned(), Duration::ZERO).await;
        assert_eq!(response.status(), StatusCode::OK);
        let sent = captured(server).await.unwrap();
        let head = sent.head.to_ascii_lowercase();
        assert!(head.contains("x-custom: nested"));
        assert!(head.contains("x-priority: top"));
        assert!(head.contains("x-goog-api-key: studio-key"));
    }

    #[tokio::test]
    async fn studio_mock() {
        let body = r#"{"model":"studio","prompt":"dusk","mock_response":{"id":"offline","object":"video","status":"queued"}}"#;
        let server = serve(reply("200 OK", &[], "unexpected"), Duration::ZERO).unwrap();
        let base = format!("http://{}", server.address);
        let mut source = config(
            &base,
            Deployment::Studio,
            ", dangerously_allow_mock_testing_request_params: true",
        );
        source
            .model_list
            .first_mut()
            .unwrap()
            .litellm_params
            .api_key = None;
        let (app, _state) = boot(&source).await;
        let response = app.oneshot(studio_request(body.to_owned())).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        let result: JsonValue = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(result.get("id").unwrap(), "offline");
        assert!(matches!(
            captured(server).await,
            Err(FixtureError::NoRequest)
        ));
    }

    #[rstest]
    #[case::generation(None)]
    #[case::status(Some(""))]
    #[case::content(Some("/content"))]
    #[tokio::test]
    async fn studio_missing_key(#[case] suffix: Option<&str>) {
        let server = serve(reply("200 OK", &[], "unexpected"), Duration::ZERO).unwrap();
        let base = format!("http://{}", server.address);
        let mut source = config(&base, Deployment::Studio, "");
        let row = source.model_list.first_mut().unwrap();
        row.litellm_params.api_key = None;
        let (app, _state) = boot(&source).await;
        let input = match suffix {
            Some(path) => {
                let id = encode_video_id_with_provider("operations/scene1", "gemini", Some(STUDIO));
                studio_lookup(&id, path)
            }
            None => studio_request(r#"{"model":"studio","prompt":"dusk"}"#.to_owned()),
        };
        let response = app.oneshot(input).await.unwrap();
        let result = check_error(response, StatusCode::BAD_REQUEST, "invalid_request_error").await;
        let message = StudioVeoError::MissingApiKey.to_string();
        assert_eq!(result.pointer("/error/message").unwrap(), message.as_str());
        assert!(matches!(
            captured(server).await,
            Err(FixtureError::NoRequest)
        ));
    }

    #[tokio::test]
    async fn studio_missing_prompt() {
        let (response, server) =
            studio_post(r#"{"model":"studio"}"#.to_owned(), Duration::ZERO).await;
        check_error(response, StatusCode::BAD_REQUEST, "invalid_request_error").await;
        assert!(matches!(
            captured(server).await,
            Err(FixtureError::NoRequest)
        ));
    }

    #[rstest]
    #[case::maximum(98, 1, "{}", StatusCode::OK)]
    #[case::count(99, 1, "{}", StatusCode::BAD_REQUEST)]
    #[case::combined(98, 1, r#"{"x-custom":"nested"}"#, StatusCode::BAD_REQUEST)]
    // x-0, the API key and the JSON content type account for 55 bytes of the 64 KiB limit.
    #[case::byte_limit(1, 65_481, "{}", StatusCode::OK)]
    #[case::bytes(1, 65_482, "{}", StatusCode::BAD_REQUEST)]
    #[tokio::test]
    async fn studio_headers(
        #[case] count: usize,
        #[case] length: usize,
        #[case] nested: &str,
        #[case] status: StatusCode,
    ) {
        let value = "v".repeat(length);
        let headers = (0..count)
            .map(|index| format!(r#""x-{index}":"{value}""#))
            .collect::<Vec<_>>()
            .join(",");
        let body = format!(
            r#"{{"model":"studio","prompt":"sky","extra_headers":{{{headers}}},"extra_body":{{"extra_headers":{nested}}}}}"#
        );
        let (response, server) = studio_post(body, Duration::ZERO).await;
        assert_eq!(response.status(), status);
        if status.is_success() {
            let sent = captured(server).await.unwrap();
            assert!(sent.head.to_ascii_lowercase().contains("x-0: v"));
        } else {
            assert!(matches!(
                captured(server).await,
                Err(FixtureError::NoRequest)
            ));
        }
    }
}
