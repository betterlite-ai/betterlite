#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::types::VideoCallArgs;
use betterlite_core::api::video_router_calls::user_config::VideoUserPorts;
use betterlite_core::operation::video_content::{Direct, VideoContentRequest};
use betterlite_core::operation::video_generation::Job;
use betterlite_guardrails::guardrail_startup::from_config::start_from_config;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::serve_each;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
use betterlite_openai::videos::VideoOptions;
use betterlite_router::model_catalog_lookup::error::LookupError;
use rstest::rstest;
use tokio::sync::OnceCell;
use tokio::task::JoinSet;
use uuid::Uuid;

use super::mount;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::video_content_remix_routes::tests::{
    VIDEO, captured, error_fields, fixture, request, send, state,
};
use crate::api::video_content_remix_routes::{Resolver, Routes, Startup};
use crate::app::callbacks::start;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::user_router::UserRouterSource;
use crate::app::tests::started_state;
use crate::guardrails::pre_call_hook::record_evaluations;
use crate::management_effects::wrapper::default_management_auth;
use crate::pre_call::failure::PreCallFailure;
use crate::pre_call::ports::PreCallHooks;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::routes::key_auth::with_key_auth;
use crate::routes::tests::router;

mod create_upload;

async fn guardrailed_app(address: SocketAddr, include_call_id: bool) -> Router {
    let source = format!(
        "general_settings: {{master_key: sk-master, include_call_id_in_error_body: {include_call_id}}}
model_list:
  - model_name: cinema
    litellm_params: {{model: openai/sora-2, api_key: deployed, api_base: 'http://{address}'}}
    model_info: {{id: cinema}}
guardrails:
  - guardrail_name: prisma
    litellm_params: {{guardrail: panw_prisma_airs, mode: pre_call, api_base: 'http://{address}', api_key: scanner, profile_name: profile}}
  - guardrail_name: first
    litellm_params: {{guardrail: generic_guardrail_api, mode: pre_call, default_on: true, api_base: 'http://{address}', api_key: sk-first}}
  - guardrail_name: second
    litellm_params: {{guardrail: generic_guardrail_api, mode: pre_call, default_on: true, api_base: 'http://{address}', api_key: sk-second}}"
    );
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap();
    let state = started_state(&config).await;
    start_from_config(
        &state.shared.guardrails.runtime,
        &config.sections.guardrail_params,
    )
    .await
    .unwrap();
    start(&state).await.unwrap();
    router(state, Router::new(), Router::new())
}

async fn denied_video(
    path: &str,
    request_body: &str,
    include_call_id: bool,
    allow: Option<&str>,
) -> (HeaderMap, Vec<Captured>) {
    let fields = [("content-type", "application/json")];
    let block = r#"{"action":"BLOCKED","blocked_reason":"restricted prompt"}"#;
    let answers = allow
        .into_iter()
        .chain([block])
        .map(|body| reply("200 OK", &fields, body));
    let upstream = serve_each(answers.collect()).unwrap();
    let app = guardrailed_app(upstream.address, include_call_id).await;
    let mut input = request(Method::POST, path, request_body);
    input
        .headers_mut()
        .insert("x-litellm-call-id", "video-call".parse().unwrap());
    let (headers, bytes) = send(app, input, StatusCode::BAD_REQUEST).await;
    assert_eq!(headers["x-litellm-call-id"], "video-call");
    assert_eq!(headers["x-litellm-response-cost"], "0");
    assert_eq!(headers["x-litellm-key-spend"], "0");
    error_fields(&bytes, "invalid_request_error", None, "400");
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    let expected = include_call_id.then(|| JsonValue::from("video-call"));
    assert_eq!(body.pointer("/error/litellm_call_id"), expected.as_ref());
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || upstream.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    (headers, sent)
}

#[rstest]
#[case::generation("/v1/videos".to_owned(), r#"{"model":"cinema","prompt":"new"}"#.to_owned())]
#[case::remix(
    format!("/v1/videos/{}/remix", encode_video_id_with_provider("video_123", "openai", Some("cinema"))),
    PROMPT.to_owned(),
)]
#[case::edit("/v1/videos/edits".to_owned(), video_reference())]
#[case::extension("/v1/videos/extensions".to_owned(), video_reference())]
#[tokio::test]
async fn guardrail_denial(
    #[case] path: String,
    #[case] request_body: String,
    #[values(false, true)] include_call_id: bool,
) {
    let allow = r#"{"action":"NONE"}"#;
    let (headers, sent) = denied_video(&path, &request_body, include_call_id, Some(allow)).await;
    assert_eq!(headers["x-litellm-applied-guardrails"], "first,second");
    assert_eq!(sent.len(), 2);
    let first = scan_trace(&sent[0].body);
    assert_eq!(first, scan_trace(&sent[1].body));
}

#[rstest]
#[case::explicit(
    r#"{"model":"cinema","prompt":"new","guardrails":["first","second"]}"#,
    "first,second"
)]
#[case::default_on(r#"{"model":"cinema","prompt":"new"}"#, "first")]
#[tokio::test]
async fn first_block_keeps_selection(#[case] body: &str, #[case] applied: &str) {
    let (headers, sent) = denied_video("/v1/videos", body, false, None).await;
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0]
            .head
            .lines()
            .any(|header| { header.eq_ignore_ascii_case("x-api-key: sk-first") })
    );
    assert_eq!(headers["x-litellm-applied-guardrails"], applied);
    assert!(!headers.contains_key("x-litellm-guardrail-scan-id"));
    assert!(!headers.contains_key("x-litellm-guardrail-scan-metadata"));
}

#[tokio::test]
async fn block_keeps_prisma_scan() {
    let body = r#"{"model":"cinema","prompt":"new","guardrails":["prisma","first"]}"#;
    let allow = r#"{"action":"allow","category":"benign","scan_id":"video-1","report_id":"Rvideo-1","profile_name":"profile","tr_id":"video-call"}"#;
    let (headers, sent) = denied_video("/v1/videos", body, false, Some(allow)).await;
    assert_eq!(sent.len(), 2);
    let prisma: JsonValue = serde_json::from_str(&sent[0].body).unwrap();
    let generic: JsonValue = serde_json::from_str(&sent[1].body).unwrap();
    assert_eq!(prisma["contents"][0_usize]["prompt"], "new");
    assert_eq!(generic["texts"][0_usize], "new");
    assert_eq!(headers["x-litellm-applied-guardrails"], "prisma,first");
    assert_eq!(headers["x-litellm-guardrail-scan-id"], "video-1");
    assert_eq!(headers["x-litellm-guardrail-scan-metadata"], PRISMA_SCAN);
}

const PRISMA_SCAN: &str = r#"[{"guardrail":"prisma","stage":"pre_call","provider":"panw_prisma_airs","scan_id":"video-1"}]"#;

struct BlockAfterScan(&'static str);

#[async_trait]
impl PreCallHooks<MessagesKey> for BlockAfterScan {
    async fn pre_call_hook(
        &self,
        _key: &MessagesKey,
        _data: Object,
        _route_type: RouteType,
        _skip_guardrails: bool,
    ) -> Result<Object, PreCallFailure> {
        let scan = JsonValue::from_iter([
            ("guardrail_scan_ids", JsonValue::from(["video-1"])),
            (
                "guardrail_scan_metadata",
                serde_json::from_str(PRISMA_SCAN).unwrap(),
            ),
        ]);
        record_evaluations(&Object::from_iter([(self.0.to_owned(), scan)]));
        Err(PreCallFailure::Http {
            status: 400,
            detail: JsonValue::from("restricted prompt"),
        })
    }
}

#[rstest]
#[case::metadata("metadata")]
#[case::litellm_metadata("litellm_metadata")]
#[tokio::test]
async fn failure_keeps_prisma_scan(#[case] bucket: &'static str) {
    let server = state("http://127.0.0.1:9", "");
    let mut step =
        PreCallStep::standalone(PreCallSettings::default(), Arc::clone(&server.redactor));
    step.ports.hooks = Arc::new(BlockAfterScan(bucket));
    let auth = default_management_auth(None).unwrap();
    let key = MessagesKey::new(&auth).unwrap();
    let (parts, _) = request(Method::POST, "/v1/videos", "").into_parts();
    let input = PreCallInput {
        data: serde_json::from_str(r#"{"model":"cinema","prompt":"new","metadata":{"keep":"standard"},"litellm_metadata":{"keep":"litellm"}}"#).unwrap(),
        request: &parts,
        key: &key,
        route_type: RouteType::VideoGeneration,
        version: None,
        model: None,
        skip_guardrails: false,
    };
    let Err(error) = step.run(input.data.clone(), &input, None).await else {
        panic!("the guardrail must reject the request")
    };
    assert_eq!(
        error.failure,
        PreCallFailure::Http {
            status: 400,
            detail: JsonValue::from("restricted prompt"),
        }
    );
    assert_eq!(error.data["metadata"]["keep"], "standard");
    assert_eq!(error.data["litellm_metadata"]["keep"], "litellm");
    let snapshot = &error.data[bucket];
    assert_eq!(snapshot["guardrail_scan_ids"], JsonValue::from(["video-1"]));
    let details: JsonValue = serde_json::from_str(PRISMA_SCAN).unwrap();
    assert_eq!(snapshot["guardrail_scan_metadata"], details);
}

fn video_reference() -> String {
    let id = encode_video_id_with_provider("video_123", "openai", Some("cinema"));
    format!(r#"{{"prompt":"new","video":{{"id":"{id}"}}}}"#)
}

fn scan_trace(body: &str) -> Uuid {
    let scan: JsonValue = serde_json::from_str(body).unwrap();
    let trace = Uuid::parse_str(scan["litellm_trace_id"].as_str().unwrap()).unwrap();
    assert_eq!(trace.get_version_num(), 4_usize);
    assert_eq!(scan["litellm_call_id"], "video-call");
    trace
}

// The pre-call step routes every call to the cinema deployment at the mock provider.
const DEFAULTS: &str = "  completion_model: cinema\n";
const LIST: &str =
    r#"{"object":"list","data":[{"id":"video_new","object":"video","status":"queued"}]}"#;
const PROMPT: &str = r#"{"prompt":"new"}"#;
const REFUSAL: &str = r#"{"error":{"message":"provider said no"}}"#;

// Every SDK call the routes made, with the data map and file parts it received.
#[derive(Default)]
struct Recorder(Mutex<Vec<(Job, VideoCallArgs)>>);

#[async_trait]
impl Direct for Recorder {
    async fn content(&self, _fields: VideoOptions) -> Result<Vec<u8>, VideoRouterError> {
        panic!("the create, list and status routes never download")
    }

    async fn remix(&self, _fields: VideoOptions) -> Result<JsonValue, VideoRouterError> {
        panic!("the create, list and status routes never remix")
    }

    async fn call(&self, job: Job, args: VideoCallArgs) -> Result<JsonValue, VideoRouterError> {
        self.0.lock().unwrap().push((job, args));
        Ok(JsonValue::from("recorded"))
    }
}

// No router view and a user model, so every plan is Direct and reaches the recorder.
fn recording_app(recorder: &Arc<Recorder>) -> Router {
    let server = state("http://127.0.0.1:9", "");
    let direct = Arc::clone(recorder);
    // B844's lookup over a fixed table; any other id means the route looked up what it should skip.
    let resolve: Arc<Resolver> = Arc::new(|id: &str| -> Result<Option<String>, LookupError> {
        match id {
            "fixed" => Ok(Some("cinema".to_owned())),
            "blank" => Ok(Some(String::new())),
            "unknown" => Ok(None),
            other => panic!("no lookup expected for {other:?}"),
        }
    });
    let startup = Arc::new(Startup {
        server: Arc::clone(&server),
        ready: OnceCell::new(),
        build: Box::new(move |state| {
            let calls = Arc::clone(&direct);
            let users: Arc<VideoUserPorts> = Arc::new(UserRouterSource {
                state: Arc::clone(state),
            });
            Routes {
                server: Arc::clone(state),
                step: pre_call_step(state),
                resolve: Arc::clone(&resolve),
                bind: Arc::new(move |output, _| {
                    Ok(VideoContentRequest {
                        fields: output.data,
                        uploads: Vec::new(),
                        view: None,
                        user_model: Some("user".to_owned()),
                        direct: Arc::<Recorder>::clone(&calls),
                        router: None,
                        users: Arc::clone(&users),
                        team_id: None,
                        admin_without_team: false,
                    })
                }),
            }
        }),
    });
    with_key_auth(mount(startup), &server)
}

async fn recorded_call(input: Request<Body>) -> (Job, VideoCallArgs) {
    let recorder = Arc::new(Recorder::default());
    send(recording_app(&recorder), input, StatusCode::OK).await;
    let mut calls = recorder.0.lock().unwrap();
    assert_eq!(calls.len(), 1);
    calls.pop().unwrap()
}

async fn recorded(input: Request<Body>) -> (Job, VideoOptions) {
    let (job, args) = recorded_call(input).await;
    assert!(args.uploads.is_empty());
    (job, args.fields)
}

#[tokio::test]
async fn list_omits_video_scan_trace() {
    let (job, fields) = recorded(request(Method::GET, "/v1/videos", "")).await;
    assert_eq!(job, Job::List);
    assert!(!fields.contains_key("litellm_trace_id"));
}

fn hinted(method: Method, path: &str, header: Option<&str>, body: &str) -> Request<Body> {
    let mut input = request(method, path, body);
    if let Some(value) = header {
        input
            .headers_mut()
            .insert("custom-llm-provider", value.parse().unwrap());
    }
    input
}

#[rstest]
#[case::create(Method::POST, "/videos", VIDEO, Ok("POST /videos HTTP/1.1"))]
#[case::v1_create(Method::POST, "/v1/videos", VIDEO, Ok("POST /videos HTTP/1.1"))]
#[case::list(
    Method::GET,
    "/videos?limit=2&order=asc",
    LIST,
    Ok("GET /videos HTTP/1.1")
)]
#[case::v1_list(Method::GET, "/v1/videos", LIST, Ok("GET /videos HTTP/1.1"))]
#[case::status(
    Method::GET,
    "/videos/video_123",
    VIDEO,
    Ok("GET /videos/video_123 HTTP/1.1")
)]
#[case::v1_status(
    Method::GET,
    "/v1/videos/video_123",
    VIDEO,
    Ok("GET /videos/video_123 HTTP/1.1")
)]
#[case::collection_delete(Method::DELETE, "/videos", VIDEO, Err("POST"))]
#[case::v1_collection_put(Method::PUT, "/v1/videos", VIDEO, Err("POST"))]
#[case::item_post(Method::POST, "/videos/video_123", VIDEO, Err("GET"))]
#[case::v1_item_delete(Method::DELETE, "/v1/videos/video_123", VIDEO, Err("GET"))]
#[tokio::test]
async fn route_aliases(
    #[case] method: Method,
    #[case] path: &str,
    #[case] reply: &str,
    #[case] expected: Result<&str, &str>,
) {
    let (routes, server) = fixture("200 OK", reply, DEFAULTS);
    // The edge installs a default 405 after the route middleware has been applied.
    let app = routes.method_not_allowed_fallback(|| async { StatusCode::METHOD_NOT_ALLOWED });
    let input = request(method, path, PROMPT);
    match expected {
        Ok(line) => {
            let (headers, _) = send(app, input, StatusCode::OK).await;
            assert!(headers.contains_key("x-litellm-call-id"));
            assert_eq!(captured(server).await.unwrap().line, line);
        }
        Err(allow) => {
            let (headers, bytes) = send(app, input, StatusCode::METHOD_NOT_ALLOWED).await;
            assert_eq!(headers.get("allow").unwrap(), allow);
            assert_eq!(bytes.as_ref(), br#"{"detail":"Method Not Allowed"}"#);
            assert!(matches!(
                captured(server).await,
                Err(FixtureError::NoRequest)
            ));
        }
    }
}

#[rstest]
#[case::query_nested(
    "/videos?limit=2&after=video_a&order=asc&limit=3",
    None,
    "",
    None,
    r#"{"limit":"3","after":"video_a","order":"asc"}"#
)]
#[case::header_first(
    "/videos?custom_llm_provider=query",
    Some("header"),
    r#"{"custom_llm_provider":"body"}"#,
    Some("header"),
    r#"{"custom_llm_provider":"query"}"#
)]
#[case::empty_header(
    "/v1/videos?custom_llm_provider=query",
    Some(""),
    r#"{"custom_llm_provider":"body"}"#,
    Some("query"),
    r#"{"custom_llm_provider":"query"}"#
)]
#[case::body_last(
    "/videos",
    None,
    r#"{"custom_llm_provider":"body"}"#,
    Some("body"),
    "{}"
)]
#[case::empty_body("/videos", None, r#"{"custom_llm_provider":""}"#, None, "{}")]
#[case::empty_query(
    "/videos?custom_llm_provider=",
    None,
    r#"{"custom_llm_provider":"body"}"#,
    Some("body"),
    r#"{"custom_llm_provider":""}"#
)]
#[tokio::test]
async fn list_query_params(
    #[case] path: &str,
    #[case] header: Option<&str>,
    #[case] body: &str,
    #[case] provider: Option<&str>,
    #[case] query: &str,
) {
    let (job, fields) = recorded(hinted(Method::GET, path, header, body)).await;
    assert_eq!(job, Job::List);
    let nested: JsonValue = serde_json::from_str(query).unwrap();
    assert_eq!(fields.get("query_params").unwrap(), &nested);
    let spread = ["limit", "after", "order"].map(|key| fields.contains_key(key));
    assert_eq!(spread, [false; 3]);
    let chosen = fields
        .get("custom_llm_provider")
        .map(|value| value.as_str().unwrap());
    assert_eq!(chosen, provider);
}

#[rstest]
#[case::header_first(
    "?custom_llm_provider=query",
    Some("header"),
    r#"{"custom_llm_provider":"body"}"#,
    "embedded",
    "header"
)]
#[case::empty_header(
    "?custom_llm_provider=query",
    Some(""),
    r#"{"custom_llm_provider":"body"}"#,
    "embedded",
    "query"
)]
#[case::body_third("", None, r#"{"custom_llm_provider":"body"}"#, "embedded", "body")]
#[case::empty_query(
    "?custom_llm_provider=",
    Some(""),
    r#"{"custom_llm_provider":"body"}"#,
    "embedded",
    "body"
)]
#[case::embedded_fourth("", None, r#"{"custom_llm_provider":""}"#, "embedded", "embedded")]
#[case::openai_last("", Some(""), "", "", "openai")]
#[tokio::test]
async fn status_provider_order(
    #[case] query: &str,
    #[case] header: Option<&str>,
    #[case] body: &str,
    #[case] embedded: &str,
    #[case] provider: &str,
) {
    let id = encode_video_id_with_provider("video_123", embedded, None);
    let path = format!("/v1/videos/{id}{query}");
    let (job, fields) = recorded(hinted(Method::GET, &path, header, body)).await;
    assert_eq!(job, Job::Status);
    assert_eq!(fields.get("custom_llm_provider").unwrap(), provider);
    // The raw path value; B3339's call decodes it again.
    assert_eq!(fields.get("video_id").unwrap(), id.as_str());
    assert!(fields.get("model").is_none_or(JsonValue::is_null));
}

#[rstest]
#[case::public_name(Some("fixed"), Some("cinema"))]
#[case::empty_name(Some("blank"), None)]
#[case::no_name(Some("unknown"), None)]
#[case::no_model_id(None, None)]
#[case::empty_model_id(Some(""), None)]
#[tokio::test]
async fn status_model_lookup(#[case] model_id: Option<&str>, #[case] model: Option<&str>) {
    let id = encode_video_id_with_provider("video_123", "openai", model_id);
    let input = request(Method::GET, &format!("/videos/{id}"), "");
    let (job, fields) = recorded(input).await;
    assert_eq!(job, Job::Status);
    let named = fields.get("model").and_then(JsonValue::as_str);
    assert_eq!(named, model);
}

// A missing reply means the gateway answers before any provider request.
#[rstest]
#[case::status_failure(
    request(Method::GET, "/videos/video_123", ""),
    Some(("404 Not Found", DEFAULTS)),
    404,
    None
)]
// The pinned proxy attempts to validate the 404 error as a VideoObject.
#[case::status_not_found(
    request(
        Method::GET,
        &format!("/v1/videos/{}", encode_video_id_with_provider("video_123", "openai", Some("fixed"))),
        ""
    ),
    Some(("404 Not Found", "")),
    404,
    None
)]
#[case::create_failure(
    request(Method::POST, "/v1/videos", PROMPT),
    Some(("400 Bad Request", DEFAULTS)),
    400,
    None
)]
#[case::list_failure(
    request(Method::GET, "/videos", ""),
    Some(("404 Not Found", DEFAULTS)),
    404,
    None
)]
#[case::unknown_status_provider(
    hinted(Method::GET, "/videos/video_123", Some("other"), ""),
    None,
    400,
    None
)]
#[case::unknown_status_query(
    request(Method::GET, "/videos/video_123?custom_llm_provider=unknown", ""),
    None,
    400,
    None
)]
#[case::unknown_list_provider(
    request(Method::GET, "/v1/videos?custom_llm_provider=other", ""),
    None,
    400,
    None
)]
#[case::missing_list_provider(request(Method::GET, "/videos", ""), None, 400, None)]
#[case::malformed_body(request(Method::POST, "/videos", "{"), None, 400, Some("request_body"))]
#[tokio::test]
async fn error_envelopes(
    #[case] input: Request<Body>,
    #[case] reply: Option<(&str, &str)>,
    #[case] status: u16,
    #[case] param: Option<&str>,
) {
    let (upstream, defaults) = reply.unwrap_or(("200 OK", ""));
    let (app, server) = fixture(upstream, REFUSAL, defaults);
    let expected = StatusCode::from_u16(status).unwrap();
    let (headers, bytes) = send(app, input, expected).await;
    error_fields(&bytes, "invalid_request_error", param, expected.as_str());
    let document: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert!(document.pointer("/error/message").is_some());
    // The body is read before the processor assigns a call id.
    if param != Some("request_body") {
        assert!(headers.contains_key("x-litellm-call-id"));
    }
    if reply.is_some() {
        captured(server).await.unwrap();
    } else {
        assert!(matches!(
            captured(server).await,
            Err(FixtureError::NoRequest)
        ));
    }
}

#[rstest]
#[case::create("/videos", Method::POST)]
#[case::v1_create("/v1/videos", Method::POST)]
#[case::list("/videos", Method::GET)]
#[case::v1_list("/v1/videos", Method::GET)]
#[case::status("/videos/video_123", Method::GET)]
#[case::v1_status("/v1/videos/video_123", Method::GET)]
#[tokio::test]
async fn auth_failures(
    #[case] path: &str,
    #[case] method: Method,
    #[values(None, Some("Bearer wrong"))] key: Option<&str>,
) {
    let (app, server) = fixture("200 OK", VIDEO, DEFAULTS);
    let mut input = Request::builder().method(method).uri(path);
    if let Some(value) = key {
        input = input.header("authorization", value);
    }
    // With no DB a non-master key reaches the same no_db_connection error as the remix routes.
    let (status, kind, param) = if key.is_some() {
        (StatusCode::BAD_REQUEST, "no_db_connection", None)
    } else {
        (StatusCode::UNAUTHORIZED, "auth_error", Some("None"))
    };
    let (_, bytes) = send(app, input.body(Body::from(PROMPT)).unwrap(), status).await;
    error_fields(&bytes, kind, param, status.as_str());
    assert!(matches!(
        captured(server).await,
        Err(FixtureError::NoRequest)
    ));
}
