#![cfg(test)]

use async_trait::async_trait;
use axum::Router;
use axum::body::to_bytes;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::video_router_calls::route::VideoRouteView as _;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoCallKind, VideoReply};
use betterlite_error::error::ErrorClass;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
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
        args: RequestMap::from([("video_id".to_owned(), Json::Text("video_1".to_owned()))]),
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
    assert_eq!(
        runtime.resolve_model_name("fixed").unwrap().as_deref(),
        Some("cinema")
    );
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
