use std::collections::BTreeMap;
use std::error::Error as _;
use std::future;
use std::io;
use std::mem;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::Response;
use axum::routing::post;
use axum::{Extension, Router};
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_bedrock::embedding_call::Clock;
use betterlite_bedrock::signing::executor::AwsSigningExecutor;
use betterlite_bedrock::signing::headers::replace;
use betterlite_bedrock::signing::json_post::{JsonPost, sign_aws_json_post};
use betterlite_config::sections::settings::{DbRow, JsonValue};
use betterlite_core::api::request_body::{JsonObject, RequestBodyError};
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};
use betterlite_server_passthrough::passthrough_openai_routes::ports::{RouteCall, RouteParams};
use betterlite_server_passthrough::passthrough_speech_routes::TRANSCRIBE_ROUTE;
use betterlite_server_passthrough::passthrough_speech_routes::ports::{
    SpeechBodies as _, SpeechBodyError, SpeechForward, SpeechRelay as _, SpeechSecretError,
    SpeechSecrets, SpeechSettings as _, TRANSCRIBE_MEDIA_BUCKETS,
};
use betterlite_transcribe::live::signing::AwsSigner as _;
use futures_util::stream::{once, pending};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::net::TcpListener;
use tokio::sync::{AcquireError, Semaphore};
use tokio::task::{JoinError, JoinSet};
use tokio::time::error::Elapsed;
use tokio::time::{Instant, sleep, timeout};
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{MASTER, MASTER_KEY, Reply, booted, call, detail, loaded, state_for};
use crate::app::pass_through::mount;
use crate::app::pass_through::routes::aws_speech::speech::caller::with_caller;
use crate::app::pass_through::routes::aws_speech::speech::live::{
    BoundedSecrets, LiveSettings, SECRET_WAIT,
};
use crate::app::pass_through::routes::aws_speech::speech::signer::SpeechSigner;
use crate::app::pass_through::routes::aws_speech::speech::{
    RequestBodies, RouteRelay, RuntimeRates,
};
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::auth::auth_identity::AuthContext;
use crate::auth::route_match;
use crate::auth_context::testing::{caller_through_key_stage, master_caller};
use crate::bedrock_comprehend_routes::ports::AwsCredentials;
use crate::pass_through_logging::transcribe_logging::TranscribeRates as _;
use crate::passthrough_route_factory::state::PassThroughState as RequestState;
use crate::passthrough_route_factory::{EndpointCall, PassThroughRouteParams};
use crate::passthrough_route_helpers::routes::PassThroughRoutes;
use crate::state::ServerState;

const AZURE_ALLOW: &str = "GET, POST, PUT, DELETE, PATCH";
const AZURE_PATH: &str = "/azure_speech/speech/recognition";
const AZURE_ROOT: &str = "/azure_speech/";
const TRANSCRIBE_PATH: &str = "/transcribe/ListTranscriptionJobs";
const TRANSCRIBE_SDK: &str = "/transcribe";
const UNSUPPORTED_PATH: &str = "Unsupported Azure Speech path: /speech/recognition. Supported prefixes are /speech/ and /speechtotext/; set AZURE_SPEECH_REGION or AZURE_SPEECH_API_BASE in the proxy environment.";
const UNSUPPORTED_ROOT: &str = "Unsupported Azure Speech path: /. Supported prefixes are /speech/ and /speechtotext/; set AZURE_SPEECH_REGION or AZURE_SPEECH_API_BASE in the proxy environment.";
const MISSING_KEY: &str =
    "Azure Speech credentials not found. Set AZURE_SPEECH_API_KEY in the proxy environment.";
const UNKNOWN_OPERATION: &str =
    "Unsupported Amazon Transcribe operation: DetectNothing. Supported operations: ";
const SDK_TARGET: &str = "Expected an X-Amz-Target header of the form Transcribe.<Operation>";
const STREAM_MEMBER: &str = "'stream' is not an Amazon Transcribe request member";
const NOT_OBJECT: &str = "Request body must be a JSON object";
const REGION: &str = "us-east-1";
const TARGET_URL: &str = "https://transcribe.us-east-1.amazonaws.com/";
const MEDIA_URL: &str = "https://oracle-media.s3.us-east-1.amazonaws.com/call.wav";
const NO_MASTER: &str = "general_settings: {}\n";
const PUBLIC_SDK: &str =
    "general_settings:\n  master_key: sk-aws-routes-master\n  public_routes: ['/transcribe']\n";
const START_PATH: &str = "/transcribe/StartTranscriptionJob";
// the owner tag fails after the bucket check, so an admitted bucket ends before signing or any network
const OWNER_TAGGED: &str = r#"{"TranscriptionJobName":"job-1","MediaFormat":"wav","Media":{"MediaFileUri":"s3://media-bucket/a.wav"},"Tags":[{"Key":"litellm-owner","Value":"team:x"}]}"#;
const UNLISTED: &str = "general_settings.transcribe_media_buckets must list permitted S3 buckets";
const OUTSIDE: &str =
    "Media.MediaFileUri must name a bucket in general_settings.transcribe_media_buckets";
const OWNER_ASSIGNED: &str = "The litellm-owner tag is assigned by the proxy";
const ACCOUNT_WIDE: &str = "ListTranscriptionJobs can access every Transcribe resource in the AWS account; only a proxy admin may call it";

async fn replied(response: Response) -> Reply {
    let status = response.status();
    let body = to_bytes(response.into_body(), 4096).await.unwrap();
    Reply {
        status,
        allow: None,
        body: body.to_vec(),
    }
}

// a database write to general_settings, as the settings sync publishes it
fn listed(state: &ServerState, buckets: &str) {
    let value = serde_json::from_str::<JsonValue>(buckets).unwrap();
    state.shared.config_sync.policy.general().apply_db_row(
        DbRow::GeneralSettings,
        BTreeMap::from([(TRANSCRIBE_MEDIA_BUCKETS.to_owned(), value)]),
    );
}

// the speech routes read get_secret_str through the credential router's own secrets, which a booted proxy shares with the live map
async fn router_environment(state: &Arc<ServerState>, variables: &[(&str, &str)]) {
    let secrets = state
        .shared
        .config_sync
        .pass_through
        .credentials
        .read()
        .unwrap()
        .secrets
        .clone();
    *secrets.environment.lock().await = variables
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
}

#[rstest]
#[case::get("GET", AZURE_PATH, UNSUPPORTED_PATH)]
#[case::post("POST", AZURE_PATH, UNSUPPORTED_PATH)]
#[case::put("PUT", AZURE_PATH, UNSUPPORTED_PATH)]
#[case::delete("DELETE", AZURE_PATH, UNSUPPORTED_PATH)]
#[case::patch("PATCH", AZURE_PATH, UNSUPPORTED_PATH)]
#[case::root_get("GET", AZURE_ROOT, UNSUPPORTED_ROOT)]
#[case::root_post("POST", AZURE_ROOT, UNSUPPORTED_ROOT)]
#[case::root_put("PUT", AZURE_ROOT, UNSUPPORTED_ROOT)]
#[case::root_delete("DELETE", AZURE_ROOT, UNSUPPORTED_ROOT)]
#[case::root_patch("PATCH", AZURE_ROOT, UNSUPPORTED_ROOT)]
#[tokio::test]
async fn azure_speech_serves_its_five_methods(
    #[case] method: &str,
    #[case] path: &str,
    #[case] answer: &str,
) {
    let reply = call(
        booted(&state_for(&loaded(MASTER))),
        method,
        path,
        None,
        "{}",
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(detail(&reply), answer);
}

#[rstest]
#[case::operation("/transcribe/DetectNothing", None)]
#[case::sdk(TRANSCRIBE_SDK, Some("Transcribe.DetectNothing"))]
#[tokio::test]
async fn transcribe_routes_reach_the_operation_check(
    #[case] path: &str,
    #[case] target: Option<&str>,
) {
    let reply = call(
        booted(&state_for(&loaded(MASTER))),
        "POST",
        path,
        target,
        "{}",
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert!(detail(&reply).starts_with(UNKNOWN_OPERATION));
}

#[tokio::test]
async fn the_sdk_route_needs_its_target_header() {
    let app = booted(&state_for(&loaded(MASTER)));
    let reply = call(app, "POST", TRANSCRIBE_SDK, None, "{}").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(detail(&reply), SDK_TARGET);
}

#[rstest]
#[case::azure_head("HEAD", AZURE_PATH, AZURE_ALLOW)]
#[case::azure_trace("TRACE", AZURE_PATH, AZURE_ALLOW)]
#[case::root_head("HEAD", AZURE_ROOT, AZURE_ALLOW)]
#[case::root_options("OPTIONS", AZURE_ROOT, AZURE_ALLOW)]
#[case::operation_get("GET", TRANSCRIBE_PATH, "POST")]
#[case::operation_put("PUT", TRANSCRIBE_PATH, "POST")]
#[case::sdk_delete("DELETE", TRANSCRIBE_SDK, "POST")]
#[case::sdk_patch("PATCH", TRANSCRIBE_SDK, "POST")]
#[tokio::test]
async fn speech_routes_refuse_other_methods(
    #[case] method: &str,
    #[case] path: &str,
    #[case] allow: &str,
) {
    let reply = call(
        booted(&state_for(&loaded(MASTER))),
        method,
        path,
        None,
        "{}",
    )
    .await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some(allow));
}

// FastAPI matches the method before user_api_key_auth runs
#[rstest]
#[case::azure("HEAD", AZURE_PATH, AZURE_ALLOW)]
#[case::sdk("GET", TRANSCRIBE_SDK, "POST")]
#[tokio::test]
async fn speech_method_checks_precede_key_auth(
    #[case] method: &str,
    #[case] path: &str,
    #[case] allow: &str,
) {
    let app = booted(&state_for(&loaded(MASTER)));
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers().get(header::ALLOW).unwrap(), allow);
}

#[rstest]
#[case::azure(AZURE_PATH)]
#[case::operation(TRANSCRIBE_PATH)]
#[case::sdk(TRANSCRIBE_SDK)]
#[tokio::test]
async fn speech_routes_require_the_configured_key(#[case] path: &str) {
    let app = booted(&state_for(&loaded(MASTER)));
    let request = Request::post(path).body(Body::from("{}")).unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

// the HEAD refusal is the mount's own, so it holds without the proxy's admission layer
#[rstest]
#[case::azure("HEAD", AZURE_PATH, AZURE_ALLOW)]
#[case::root("HEAD", AZURE_ROOT, AZURE_ALLOW)]
#[case::operation("PUT", TRANSCRIBE_PATH, "POST")]
#[tokio::test]
async fn the_bare_mount_refuses_speech_methods(
    #[case] method: &str,
    #[case] path: &str,
    #[case] allow: &str,
) {
    let app = mount(Router::new(), &state_for(&loaded(MASTER)));
    let reply = call(app, method, path, None, "{}").await;
    assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(reply.allow.as_deref(), Some(allow));
}

#[tokio::test]
async fn transcribe_reads_the_region_from_the_live_secrets() {
    let state = state_for(&loaded(MASTER));
    router_environment(&state, &[("AWS_DEFAULT_REGION", REGION)]).await;
    let body = r#"{"stream": false}"#;
    let reply = call(booted(&state), "POST", TRANSCRIBE_PATH, None, body).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(detail(&reply), STREAM_MEMBER);
}

#[tokio::test]
async fn azure_reads_its_settings_and_key_from_the_live_secrets() {
    let state = state_for(&loaded(MASTER));
    router_environment(&state, &[("AZURE_SPEECH_REGION", "eastus")]).await;
    let path = "/azure_speech/speechtotext/transcriptions:transcribe";
    let reply = call(booted(&state), "POST", path, None, "{}").await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(detail(&reply), MISSING_KEY);
}

#[rstest]
#[case::array(b"[1]", NOT_OBJECT)]
#[case::stream_null(br#"{"stream":null}"#, STREAM_MEMBER)]
#[tokio::test]
async fn transcribe_checks_json_whatever_the_content_type(
    #[case] bytes: &'static [u8],
    #[case] expected: &str,
) {
    let state = state_for(&loaded(MASTER));
    router_environment(&state, &[("AWS_REGION_NAME", REGION)]).await;
    let request = Request::post(TRANSCRIBE_PATH)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/x-protobuf")
        .body(Body::from(bytes))
        .unwrap();
    let reply = replied(booted(&state).oneshot(request).await.unwrap()).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(detail(&reply), expected);
}

// a public route skips key auth, so the caller layer reads its upload inside the same deadline
#[rstest]
#[case::azure(AZURE_PATH, MASTER)]
#[case::operation(TRANSCRIBE_PATH, MASTER)]
#[case::public(TRANSCRIBE_SDK, PUBLIC_SDK)]
#[tokio::test(start_paused = true)]
async fn stalled_speech_uploads_expire_at_the_pass_through_deadline(
    #[case] path: &str,
    #[case] config: &str,
) {
    let app = booted(&state_for(&loaded(config)));
    let request = Request::post(path)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from_stream(pending::<Result<Bytes, io::Error>>()))
        .unwrap();
    let started = Instant::now();
    let answered = timeout(Duration::from_secs(91), app.oneshot(request)).await;
    let response = answered.unwrap().unwrap();
    assert!(started.elapsed() >= Duration::from_secs(90));
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
}

#[tokio::test]
async fn the_resolved_key_supplies_the_speech_caller() {
    let subject =
        post(|Extension(auth): Extension<AuthContext>| async move { auth.principal.subject });
    let state = state_for(&loaded(NO_MASTER));
    let app = Router::new()
        .route(TRANSCRIBE_SDK, subject)
        .route_layer(from_fn_with_state(state, with_caller));
    let caller = caller_through_key_stage(r#"{"user_id":"speech-user"}"#);
    let request = Request::post(TRANSCRIBE_SDK)
        .extension(caller.principal.source_key.0.unwrap())
        .body(Body::empty())
        .unwrap();
    let reply = replied(app.oneshot(request).await.unwrap()).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.body.as_slice(), b"speech-user");
}

// without a master key user_api_key_auth hands the route an internal user, and on a public route the view-only key
#[rstest]
#[case::no_master_key(NO_MASTER)]
#[case::public_route(PUBLIC_SDK)]
#[tokio::test]
async fn an_unprojected_caller_reaches_the_route_checks(#[case] config: &str) {
    let app = booted(&state_for(&loaded(config)));
    let request = Request::post(TRANSCRIBE_SDK)
        .body(Body::from("{}"))
        .unwrap();
    let reply = replied(app.oneshot(request).await.unwrap()).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(detail(&reply), SDK_TARGET);
}

#[rstest]
#[case::no_master_key(NO_MASTER)]
#[case::public_route(PUBLIC_SDK)]
#[tokio::test]
async fn an_unprojected_caller_is_no_proxy_admin(#[case] config: &str) {
    let state = state_for(&loaded(config));
    router_environment(&state, &[("AWS_REGION_NAME", REGION)]).await;
    let target = Some("Transcribe.ListTranscriptionJobs");
    let reply = call(booted(&state), "POST", TRANSCRIBE_SDK, target, "{}").await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(detail(&reply), ACCOUNT_WIDE);
}

#[rstest]
#[case::unset(None, StatusCode::FORBIDDEN, UNLISTED)]
#[case::outside(Some(r#"["other-bucket"]"#), StatusCode::FORBIDDEN, OUTSIDE)]
#[case::allowed(Some(r#"["media-bucket"]"#), StatusCode::BAD_REQUEST, OWNER_ASSIGNED)]
#[tokio::test]
async fn a_start_job_meets_the_live_media_buckets(
    #[case] buckets: Option<&str>,
    #[case] status: StatusCode,
    #[case] expected: &str,
) {
    let state = state_for(&loaded(NO_MASTER));
    router_environment(&state, &[("AWS_REGION_NAME", REGION)]).await;
    if let Some(names) = buckets {
        listed(&state, names);
    }
    let reply = call(booted(&state), "POST", START_PATH, None, OWNER_TAGGED).await;
    assert_eq!(reply.status, status);
    assert_eq!(detail(&reply), expected);
}

#[tokio::test]
async fn a_settings_write_reaches_the_next_start_job() {
    let state = state_for(&loaded(NO_MASTER));
    router_environment(&state, &[("AWS_REGION_NAME", REGION)]).await;
    let app = booted(&state);
    listed(&state, r#"["other-bucket"]"#);
    let refused = call(app.clone(), "POST", START_PATH, None, OWNER_TAGGED).await;
    listed(&state, r#"["media-bucket"]"#);
    let admitted = call(app, "POST", START_PATH, None, OWNER_TAGGED).await;
    assert_eq!(detail(&refused), OUTSIDE);
    assert_eq!(detail(&admitted), OWNER_ASSIGNED);
}

#[tokio::test]
async fn live_settings_read_the_store_on_every_call() {
    let state = state_for(&loaded(NO_MASTER));
    let settings = LiveSettings {
        server: Arc::clone(&state),
    };
    assert_eq!(settings.transcribe_media_buckets(), None);
    listed(&state, r#"["media-bucket"]"#);
    let expected = serde_json::from_str::<JsonValue>(r#"["media-bucket"]"#).ok();
    assert_eq!(settings.transcribe_media_buckets(), expected);
}

#[derive(Default)]
enum LookupMode {
    #[default]
    Answer,
    Stall,
    Panic,
}

#[derive(Default)]
struct HeldSecrets {
    mode: LookupMode,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl SpeechSecrets for HeldSecrets {
    async fn secret_str(
        &self,
        name: &'static str,
    ) -> Result<Option<SecretString>, SpeechSecretError> {
        self.asked.lock().unwrap().push(format!("secret:{name}"));
        match self.mode {
            LookupMode::Answer => Ok(Some(SecretString::from(format!("{name}-value")))),
            LookupMode::Stall => future::pending().await,
            LookupMode::Panic => panic!("the secret manager panicked"),
        }
    }

    async fn provider_key(
        &self,
        provider: &'static str,
    ) -> Result<Option<SecretString>, SpeechSecretError> {
        self.asked.lock().unwrap().push(format!("key:{provider}"));
        Ok(Some(SecretString::from("provider-key")))
    }
}

fn bounded(inner: Arc<HeldSecrets>, slots: usize) -> BoundedSecrets {
    BoundedSecrets {
        inner,
        tasks: TaskTracker::new(),
        slots: Arc::new(Semaphore::new(slots)),
    }
}

// one slot serves both reads in turn, so each read gives its slot back once it answers
#[tokio::test]
async fn bounded_reads_answer_through_their_own_slot() {
    let inner = Arc::new(HeldSecrets::default());
    let secrets = bounded(Arc::clone(&inner), 1);
    let setting = secrets.secret_str("AZURE_SPEECH_REGION").await.unwrap();
    let key = secrets.provider_key("azure_speech").await.unwrap();
    assert_eq!(
        setting.unwrap().expose_secret(),
        "AZURE_SPEECH_REGION-value"
    );
    assert_eq!(key.unwrap().expose_secret(), "provider-key");
    assert_eq!(
        *inner.asked.lock().unwrap(),
        vec!["secret:AZURE_SPEECH_REGION", "key:azure_speech"]
    );
}

#[tokio::test]
async fn a_closed_pool_keeps_the_acquire_error_without_a_read() {
    let inner = Arc::new(HeldSecrets::default());
    let secrets = bounded(Arc::clone(&inner), 1);
    secrets.slots.close();
    let error = secrets.provider_key("azure_speech").await.unwrap_err();
    assert!(matches!(error, SpeechSecretError::Closed(_)));
    assert!(error.source().unwrap().is::<AcquireError>());
    assert!(inner.asked.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_lookup_keeps_the_join_error_and_returns_its_slot() {
    let secrets = bounded(
        Arc::new(HeldSecrets {
            mode: LookupMode::Panic,
            asked: Mutex::new(Vec::new()),
        }),
        1,
    );
    let error = secrets.secret_str("AWS_REGION_NAME").await.unwrap_err();
    assert!(error.source().unwrap().is::<JoinError>());
    assert!(matches!(error, SpeechSecretError::Join(source) if source.is_panic()));
    assert_eq!(secrets.slots.available_permits(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_stalled_lookup_ends_at_the_deadline_and_keeps_its_slot() {
    let inner = Arc::new(HeldSecrets {
        mode: LookupMode::Stall,
        asked: Mutex::new(Vec::new()),
    });
    let secrets = bounded(Arc::clone(&inner), 1);
    let started = Instant::now();
    let error = secrets.secret_str("AWS_REGION_NAME").await.unwrap_err();
    assert!(matches!(error, SpeechSecretError::TimedOut(_)));
    assert!(error.source().unwrap().is::<Elapsed>());
    assert!(started.elapsed() >= SECRET_WAIT);
    assert_eq!(secrets.slots.available_permits(), 0);
    assert_eq!(inner.asked.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_exhausted_pool_ends_at_the_deadline_without_a_read() {
    let inner = Arc::new(HeldSecrets::default());
    let secrets = bounded(Arc::clone(&inner), 0);
    let started = Instant::now();
    let error = secrets.provider_key("azure_speech").await.unwrap_err();
    assert!(matches!(error, SpeechSecretError::TimedOut(_)));
    assert!(error.source().unwrap().is::<Elapsed>());
    assert!(started.elapsed() >= SECRET_WAIT);
    assert!(inner.asked.lock().unwrap().is_empty());
}

// a route that runs past the intake deadline still answers once the intake mark is cleared
#[tokio::test(start_paused = true)]
async fn the_speech_intake_ends_where_the_route_starts() {
    let slow = post(|| async {
        sleep(Duration::from_secs(100)).await;
        StatusCode::ACCEPTED
    });
    let state = state_for(&loaded(MASTER));
    let app = Router::new()
        .route(TRANSCRIBE_ROUTE, slow)
        .route_layer(from_fn_with_state(state, with_caller))
        .layer(from_fn(route_match::stage));
    let request = Request::post(TRANSCRIBE_PATH)
        .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
        .body(Body::from("{}"))
        .unwrap();
    let answered = timeout(Duration::from_secs(101), app.oneshot(request)).await;
    assert_eq!(answered.unwrap().unwrap().status(), StatusCode::ACCEPTED);
}

#[derive(Default)]
struct Recorded {
    endpoint: String,
    target: String,
    headers: HeaderMap,
    provider: Option<String>,
    streaming: Option<bool>,
    has_custom_body: Option<bool>,
    raw_body: Option<Bytes>,
}

struct FakeRoutes {
    failing: bool,
    seen: Mutex<Recorded>,
}

#[async_trait]
impl PassThroughRoutes for FakeRoutes {
    async fn call_route(
        &self,
        params: PassThroughRouteParams,
        call: EndpointCall<'_>,
    ) -> Result<Response, Box<ProxyException>> {
        let state = call.request.extensions().get::<RequestState>();
        *self.seen.lock().unwrap() = Recorded {
            endpoint: params.endpoint,
            target: params.target,
            headers: params.custom_headers,
            provider: params.custom_llm_provider,
            streaming: params.is_streaming_request,
            has_custom_body: state.and_then(|held| {
                held.custom_body
                    .as_ref()
                    .map(|body| body.contains_key("TranscriptionJobName"))
            }),
            raw_body: state.and_then(|held| held.raw_body.clone()),
        };
        if self.failing {
            return Err(Box::new(rate_limited()));
        }
        let mut answered = Response::new(Body::empty());
        *answered.status_mut() = StatusCode::ACCEPTED;
        Ok(answered)
    }
}

fn rate_limited() -> ProxyException {
    ProxyException::new(ProxyExceptionInit {
        message: "slow down".to_owned(),
        error_type: "rate_limit_error".to_owned(),
        param: None,
        code: ExceptionCode::Text("429".to_owned()),
        headers: BTreeMap::from([("retry-after".to_owned(), "7".to_owned())]),
        openai_code: None,
        provider_specific_fields: BTreeMap::new(),
    })
}

async fn relayed(failing: bool) -> (Response, Recorded) {
    let routes = Arc::new(FakeRoutes {
        failing,
        seen: Mutex::new(Recorded::default()),
    });
    let relay = RouteRelay {
        routes: Arc::<FakeRoutes>::clone(&routes),
    };
    let mut custom_headers = HeaderMap::new();
    custom_headers.insert("x-amz-target", HeaderValue::from_static("Transcribe.X"));
    let forward = SpeechForward {
        params: RouteParams {
            endpoint: "GetTranscriptionJob".to_owned(),
            target: TARGET_URL.to_owned(),
            custom_headers,
            is_streaming_request: false,
            custom_llm_provider: Some("transcribe".to_owned()),
        },
        custom_body: Some(
            serde_json::from_str::<JsonObject>(r#"{"TranscriptionJobName":"oracle-job"}"#).unwrap(),
        ),
        raw_body: Bytes::from_static(b"signed bytes"),
    };
    let key = master_caller().principal.source_key.0.unwrap();
    let mut request = Request::new(Body::empty());
    let call = RouteCall {
        request: &mut request,
        response: Response::new(Body::empty()),
        key: &key,
    };
    let response = relay.relay(forward, call).await;
    let recorded = mem::take(&mut *routes.seen.lock().unwrap());
    (response, recorded)
}

#[tokio::test]
async fn the_relay_sets_both_state_values_and_passes_no_streaming_flag() {
    let (response, recorded) = relayed(false).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(recorded.endpoint, "GetTranscriptionJob");
    assert_eq!(recorded.target, TARGET_URL);
    assert_eq!(
        recorded.headers.get("x-amz-target").unwrap(),
        "Transcribe.X"
    );
    assert_eq!(recorded.headers.len(), 1);
    assert_eq!(recorded.provider.as_deref(), Some("transcribe"));
    assert_eq!(recorded.streaming, None);
    assert_eq!(recorded.has_custom_body, Some(true));
    assert_eq!(
        recorded.raw_body.as_deref(),
        Some(b"signed bytes".as_slice())
    );
}

// a WAV header and samples that happen to be UTF-8 but not JSON, as the handler's body parse would see them
const TEXT_AUDIO: &[u8] = b"RIFF$\x00\x00\x00WAVEfmt data audio";

#[tokio::test]
async fn opaque_audio_reaches_the_upstream_byte_for_byte() {
    let seen = Arc::new(Mutex::new(None::<Bytes>));
    let recorder = Arc::clone(&seen);
    let upstream = Router::new().fallback(move |body: Bytes| {
        let held = Arc::clone(&recorder);
        async move {
            *held.lock().unwrap() = Some(body);
            StatusCode::OK
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut serving = JoinSet::new();
    serving.spawn(async move { axum::serve(listener, upstream).await.unwrap() });
    let state = state_for(&loaded(MASTER));
    let base = format!("http://{address}");
    let environment = [
        ("AZURE_SPEECH_API_BASE", base.as_str()),
        ("AZURE_SPEECH_API_KEY", "speech-key"),
    ];
    router_environment(&state, &environment).await;
    let request =
        Request::post("/azure_speech/speech/recognition/conversation/cognitiveservices/v1")
            .header(header::AUTHORIZATION, format!("Bearer {MASTER_KEY}"))
            .header(header::CONTENT_TYPE, "audio/wav")
            .body(Body::from(TEXT_AUDIO))
            .unwrap();
    let response = booted(&state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(seen.lock().unwrap().as_deref(), Some(TEXT_AUDIO));
}

#[tokio::test]
async fn a_relay_exception_answers_its_own_status_and_headers() {
    let (response, _recorded) = relayed(true).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(response.headers().get("retry-after").unwrap(), "7");
}

#[tokio::test]
async fn the_raw_body_read_puts_the_upload_back() {
    let mut request = Request::new(Body::from("audio bytes"));
    let bytes = RequestBodies.raw_body(&mut request).await.unwrap();
    assert_eq!(bytes.as_ref(), b"audio bytes");
    let again = to_bytes(mem::take(request.body_mut()), 64).await.unwrap();
    assert_eq!(again.as_ref(), b"audio bytes");
}

#[tokio::test]
async fn a_failed_upload_is_unreadable() {
    let failed = once(async { Err::<Bytes, io::Error>(io::Error::other("upload failed")) });
    let mut request = Request::new(Body::from_stream(failed));
    let error = RequestBodies.raw_body(&mut request).await.unwrap_err();
    assert!(matches!(error, SpeechBodyError::Unreadable(_)));
}

#[tokio::test]
async fn an_oversized_upload_is_a_json_limit_error() {
    let mut request = Request::new(Body::from(vec![b' '; 16 * 1024 * 1024 + 1]));
    let error = RequestBodies.raw_body(&mut request).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechBodyError::Json(RequestBodyError::Limit(_))
    ));
}

#[rstest]
#[case::object(br#"{"MaxResults": 5}"#, 1)]
#[case::empty(b"", 0)]
#[tokio::test]
async fn the_json_read_parses_an_object(#[case] bytes: &'static [u8], #[case] members: usize) {
    let mut request = Request::new(Body::from(bytes));
    let body = RequestBodies.json_body(&mut request).await.unwrap();
    assert_eq!(body.len(), members);
}

#[rstest]
#[case::array(b"[1]", true)]
#[case::scalar(b"false", true)]
#[case::invalid(b"{", false)]
#[case::unreadable(b"\xff", false)]
#[tokio::test]
async fn the_json_read_refuses_what_is_not_an_object(
    #[case] bytes: &'static [u8],
    #[case] not_object: bool,
) {
    let mut request = Request::new(Body::from(bytes));
    let error = RequestBodies.json_body(&mut request).await.unwrap_err();
    if not_object {
        assert!(matches!(
            error,
            SpeechBodyError::Json(RequestBodyError::NotAnObject)
        ));
    } else {
        assert!(matches!(
            error,
            SpeechBodyError::Json(RequestBodyError::InvalidJson)
        ));
    }
}

fn credentials() -> Credentials {
    Credentials {
        access_key_id: SecretString::from("AKIDEXAMPLE"),
        secret_access_key: SecretString::from("secret"),
        session_token: None,
    }
}

fn frozen() -> SystemTime {
    SystemTime::UNIX_EPOCH
        .checked_add(Duration::from_secs(1_700_000_000))
        .unwrap()
}

struct FixedCredentials {
    regions: Mutex<Vec<Option<String>>>,
}

#[async_trait]
impl AwsCredentials for FixedCredentials {
    async fn credentials(&self, region: Option<&str>) -> Result<Credentials, CredentialError> {
        self.regions.lock().unwrap().push(region.map(str::to_owned));
        Ok(credentials())
    }
}

struct FrozenClock;

impl Clock for FrozenClock {
    fn now(&self) -> SystemTime {
        frozen()
    }
}

fn signer() -> (SpeechSigner, Arc<FixedCredentials>) {
    let fixed = Arc::new(FixedCredentials {
        regions: Mutex::new(Vec::new()),
    });
    let signer = SpeechSigner {
        credentials: Arc::<FixedCredentials>::clone(&fixed),
        signing: Arc::new(AwsSigningExecutor::default()),
        clock: Arc::new(FrozenClock),
    };
    (signer, fixed)
}

#[tokio::test]
async fn the_signer_signs_a_transcribe_post_for_the_region() {
    let (signer, fixed) = signer();
    let headers = [
        (
            "Content-Type".to_owned(),
            "application/x-amz-json-1.1".to_owned(),
        ),
        (
            "X-Amz-Target".to_owned(),
            "Transcribe.GetTranscriptionJob".to_owned(),
        ),
    ];
    let body = r#"{"TranscriptionJobName":"oracle-job"}"#;
    let request = signer
        .sign_json_post(REGION, TARGET_URL, body, &headers)
        .await
        .unwrap();
    let expected = sign_aws_json_post(JsonPost {
        service_name: "transcribe",
        region: Some(REGION),
        url: TARGET_URL,
        body,
        headers: &headers,
        credentials: &credentials(),
        now: frozen(),
    })
    .unwrap();
    assert_eq!(
        *fixed.regions.lock().unwrap(),
        vec![Some(REGION.to_owned())]
    );
    assert_eq!(request.url, expected.url);
    assert_eq!(request.headers, expected.headers);
    assert_eq!(request.body, body.as_bytes());
}

// LiteLLM's json.dumps escapes é, so its character count is its byte count; the UTF-8 body declares its bytes
#[tokio::test]
async fn a_non_ascii_body_declares_its_byte_length() {
    let (signer, _fixed) = signer();
    let body = r#"{"Tags":[{"Key":"team","Value":"café"}]}"#;
    let request = signer
        .sign_json_post(REGION, TARGET_URL, body, &[])
        .await
        .unwrap();
    let mut expected = sign_aws_json_post(JsonPost {
        service_name: "transcribe",
        region: Some(REGION),
        url: TARGET_URL,
        body,
        headers: &[],
        credentials: &credentials(),
        now: frozen(),
    })
    .unwrap()
    .headers;
    assert_ne!(body.len(), body.chars().count());
    replace(
        &mut expected,
        "Content-Length".to_owned(),
        body.len().to_string(),
    );
    assert_eq!(request.headers, expected);
    assert_eq!(request.body, body.as_bytes());
}

#[tokio::test]
async fn the_signer_signs_an_s3_get_for_the_region() {
    let (signer, fixed) = signer();
    let request = signer.sign_s3_get(REGION, MEDIA_URL).await.unwrap();
    assert_eq!(
        *fixed.regions.lock().unwrap(),
        vec![Some(REGION.to_owned())]
    );
    assert_eq!(request.method, "GET");
    assert_eq!(request.url, MEDIA_URL);
    assert!(request.body.is_empty());
    let authorization = request
        .headers
        .iter()
        .find(|(name, _value)| name.eq_ignore_ascii_case("authorization"))
        .map(|(_name, value)| value.clone())
        .unwrap();
    assert!(authorization.contains("/20231114/us-east-1/s3/aws4_request"));
}

#[tokio::test]
async fn runtime_rates_read_the_runtime_transcribe_rate() {
    let state = state_for(&loaded(MASTER));
    let rates = RuntimeRates {
        server: Arc::clone(&state),
    };
    let expected = shared_runtime(&state)
        .unwrap()
        .speech_rates
        .cost_per_second();
    assert!(expected.is_some());
    assert_eq!(rates.cost_per_second(), expected);
}
