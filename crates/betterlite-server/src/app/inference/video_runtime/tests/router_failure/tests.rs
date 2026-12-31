#![cfg(test)]

use super::{JOB, router_calls};
use crate::routes;
use crate::state::ServerState;
use crate::state::auth_key_lookup::tests::database;
use crate::state::shared::routed_stores;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_core::api::video_router_calls::types::VideoCallKind;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt as _;

use super::{Deployment, VideoRuntime, boot, check_counts, config, request};
use crate::api::video_content_remix_routes::tests::captured;
use crate::app::inference::router_calls::error::RouterCallsError;
use crate::app::inference::router_completion::RouterPortError;
use crate::app::inference::video_runtime::VideoRuntimeError;
use crate::routes::tests::state_for;

#[rstest]
#[case::create(VideoCallKind::Generation)]
#[case::remix(VideoCallKind::Remix)]
#[case::character(VideoCallKind::CreateCharacter)]
#[case::edit(VideoCallKind::Edit)]
#[tokio::test]
async fn construction(#[case] kind: VideoCallKind) {
    let provider = serve(reply("200 OK", &[], JOB), Duration::ZERO).unwrap();
    let base = format!("http://{}", provider.address);
    let source = config(&base, Deployment::OpenAi("cinema"), "");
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
    // Other route groups need working calls to mount while video constructors see the failure.
    let calls = router_calls(&state_for(&source)).unwrap();
    let app = routes::router(state, Router::new(), Router::new(), &calls);
    let response = app.oneshot(request(kind)).await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(matches!(
        captured(provider).await,
        Err(FixtureError::NoRequest)
    ));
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
    let (app, state) = boot(&config(&base, Deployment::OpenAi("cinema"), "")).await;
    let response = app.oneshot(request(VideoCallKind::Remix)).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{bytes:?}");
    check_counts(&state, 0);
    let sent = captured(server).await.unwrap();
    assert_eq!(sent.line, "POST /videos/video_a/remix HTTP/1.1");
}

#[tokio::test]
async fn routed_content_error_headers() {
    let failed = reply(
        "404 Not Found",
        &[
            ("x-request-id", "failed-get"),
            ("set-cookie", "provider=private"),
        ],
        r#"{"detail":"missing"}"#,
    );
    let upstream = serve(failed, Duration::ZERO).unwrap();
    let base = format!("http://{}", upstream.address);
    let mut source = config(&base, Deployment::OpenAi("fal-ai/demo"), "");
    source.model_list.first_mut().unwrap().litellm_params.model =
        Some("fal_ai/fal-ai/demo".to_owned());
    let (app, _state) = boot(&source).await;
    let id = encode_video_id_with_provider("video_1", "fal_ai", Some("fal-ai/demo"));
    let call = Request::get(format!("/videos/{id}/content"))
        .header("authorization", "Bearer oracle-master")
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(call).await.unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let headers = response.headers();
    assert_eq!(headers["llm_provider-x-request-id"], "failed-get");
    assert!(!headers.contains_key("llm_provider-set-cookie"));
    assert!(!headers.contains_key("set-cookie"));
    assert!(captured(upstream).await.unwrap().line.starts_with("GET "));
}

fn fallback_config(
    database_url: &str,
    primary: SocketAddr,
    fallback: SocketAddr,
    enforce: bool,
) -> Config {
    let source = format!(
        "general_settings:
  database_url: '{database_url}'
  master_key: oracle-master
  enforce_fallback_model_access: {enforce}
  enforce_fallback_budget: false
router_settings:
  num_retries: 0
  fallbacks: [{{cinema: [private]}}]
model_list:
  - model_name: cinema
    litellm_params: {{model: openai/sora-2, api_key: primary, api_base: 'http://{primary}'}}
    model_info: {{id: fixed}}
  - model_name: private
    litellm_params: {{model: openai/sora-2-pro, api_key: backup, api_base: 'http://{fallback}'}}
    model_info: {{id: backup}}",
    );
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap()
}

async fn seed_viewer(state: &Arc<ServerState>) {
    let stores = routed_stores(state).unwrap();
    let client = stores.writer.session().await.unwrap();
    client.execute(r#"INSERT INTO "LiteLLM_UserTable" (user_id,user_role) VALUES ('viewer','internal_user')"#, &[]).await.unwrap();
    client.execute(r#"INSERT INTO "LiteLLM_VerificationToken" (token,user_id,blocked,models) VALUES ($1,'viewer',false,'{cinema}')"#, &[&hash_token("sk-video-viewer")]).await.unwrap();
}

#[rstest]
#[case::restricted(true)]
#[case::permitted(false)]
#[tokio::test]
async fn fallback_access(#[case] enforce: bool) {
    let fixture = database().await;
    let headers = &[("content-type", "application/json")];
    let failure = reply(
        "500 Internal Server Error",
        headers,
        r#"{"error":{"message":"unavailable"}}"#,
    );
    let primary = serve(failure, Duration::ZERO).unwrap();
    let backup = JOB.replace("sora-2", "backup-renderer");
    let fallback = serve(reply("200 OK", headers, &backup), Duration::ZERO).unwrap();
    let config = fallback_config(
        fixture.options.url.expose_secret(),
        primary.address,
        fallback.address,
        enforce,
    );
    let (app, state) = boot(&config).await;
    seed_viewer(&state).await;
    let mut call = request(VideoCallKind::Generation);
    call.headers_mut()
        .insert("authorization", "Bearer sk-video-viewer".parse().unwrap());
    let response = app.oneshot(call).await.unwrap();
    assert_eq!(
        captured(primary).await.unwrap().line,
        "POST /videos HTTP/1.1"
    );
    if enforce {
        assert!(response.status().is_server_error());
        assert!(matches!(
            captured(fallback).await,
            Err(FixtureError::NoRequest)
        ));
    } else {
        check_backup(response).await;
        assert_eq!(
            captured(fallback).await.unwrap().line,
            "POST /videos HTTP/1.1"
        );
    }
    fixture.close_async().await.unwrap();
}

async fn check_backup(response: Response) {
    assert_eq!(response.status(), StatusCode::OK);
    let headers = response.headers();
    assert_eq!(headers["x-litellm-model-id"], "backup");
    assert_eq!(headers["x-litellm-attempted-fallbacks"], "1");
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["model"], "backup-renderer");
    assert!(body.get("_hidden_params").is_none());
}

#[test]
fn deployment_source() {
    use crate::app::inference::video_runtime::deployment::{SelectionError, selected};
    use betterlite_openai::chat::deployment::DeploymentError;
    use std::error::Error as _;

    let fields = serde_json::from_str(
        r#"{"model":"openai/sora-2","model_info":{"id":"clip"},"timeout":-1}"#,
    )
    .unwrap();
    let server = state_for(&config(
        "http://localhost",
        Deployment::OpenAi("cinema"),
        "",
    ));
    let Err(error) = selected(&fields, &server) else {
        panic!("invalid timeout accepted");
    };
    assert!(error.source().is_some());
    let SelectionError::Resolve(source) = &error else {
        panic!("lost deployment error");
    };
    assert!(matches!(source.as_ref(), DeploymentError::Timeout { .. }));
    assert!(error.to_string().contains("timeout"));
}

#[rstest]
#[case::unowned(None, "{}", false)]
#[case::keyless(None, r#"{"team_id":"owner"}"#, true)]
#[case::owner(Some(r#"{"team_id":"owner"}"#), r#"{"team_id":"owner"}"#, false)]
#[case::outsider(Some(r#"{"team_id":"elsewhere"}"#), r#"{"team_id":"owner"}"#, true)]
#[case::admin(
    Some(r#"{"user_role":"proxy_admin"}"#),
    r#"{"team_id":"owner"}"#,
    false
)]
#[case::scoped_admin(
    Some(r#"{"user_role":"proxy_admin","team_id":"elsewhere"}"#),
    r#"{"team_id":"owner"}"#,
    true
)]
#[tokio::test]
async fn session_mismatch(#[case] auth: Option<&str>, #[case] info: &str, #[case] denied: bool) {
    use crate::api::video_character_routes::sdk::{Calls, CharacterSession};
    use crate::app::inference::video_runtime::{Entry, VideoSession};
    use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
    use betterlite_core::api::video_router_calls::types::VideoCallArgs;
    use betterlite_error::error::ErrorClass;
    use betterlite_openai::videos::VideoOptions;
    use betterlite_sdk::call_wrapper::error::plain_error;
    use betterlite_sdk::router_video::executor::VideoEntry as _;
    use std::sync::Mutex;

    let source = config("https://example.test", Deployment::OpenAi("cinema"), "");
    let calls: Arc<dyn CharacterSession> = Arc::new(Calls {
        server: state_for(&source),
        logging: Mutex::new(None),
    });
    let caller = auth.map(|value| {
        let fields = serde_json::from_str(value).unwrap();
        Arc::new(UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap())
    });
    let entry = Entry {
        caller,
        kind: VideoCallKind::Generation,
        session: VideoSession::Characters(calls),
    };
    let mut selected: VideoOptions = serde_json::from_str(info).unwrap();
    selected.insert("id".to_owned(), JsonValue::from("cinema"));
    let args = VideoCallArgs {
        fields: VideoOptions::from_iter([("model_info".to_owned(), JsonValue::Object(selected))]),
        uploads: Vec::new(),
        specific_deployment: false,
    };
    let failure = entry.call(args).await.unwrap_err();
    // The attempt must enforce the selected team's boundary even if the router delivered a foreign row.
    if denied {
        let ErrorClass::Api(details) = failure else {
            panic!("a foreign deployment reached the SDK");
        };
        assert_eq!(details.status, 403);
        assert_eq!(details.context.model.as_deref(), Some("cinema"));
    } else {
        assert_eq!(
            failure,
            plain_error("video call has no matching request session")
        );
    }
}
