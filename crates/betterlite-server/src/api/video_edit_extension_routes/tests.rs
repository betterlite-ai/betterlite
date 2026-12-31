#![cfg(test)]

use super::sdk::Session;
use crate::api::vector_management_read::caller::CallerView;
use crate::app::inference::pre_call::pre_call_step;
use crate::app::inference::user_router::UserRouterSource;
use crate::app::inference::video_runtime::VideoRuntime;
use crate::app::inference::video_runtime::tests::video_router;
use crate::failure_hook::hook::FailureHookInput;
use crate::guardrails::callback_caps::errors::{HttpException, ProxyHookError};
use crate::guardrails::pre_call_hook::prompt::PromptTemplates;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::PreCallInput;
use crate::proxy_logging::ports::{DuringCall, HeadersCall, PreCall, ProxyHooks, SuccessCall};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_router::router::ProxyRouter;
use crate::state::ServerState;
use betterlite_config::types::Config;
use betterlite_core::api::video_edit_call::VideoEditConfigLookup;
use betterlite_core::api::video_edit_transport::config::{Headers, Params};
use betterlite_core::api::video_edit_transport::seams::{VideoLoggingHandle as _, VideoPreCall};
use betterlite_core::api::video_extension_call::VideoExtensionConfigLookup;
use betterlite_core::api::video_router_calls::route::VideoRouteView as _;
use betterlite_core::api::video_selection::VideoConfigTag;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels as _;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_server_base::auth_context::testing::caller_through_key_stage;
use betterlite_server_base::auth_context::testing::master_caller;
use futures_util::future::BoxFuture;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::input::{InputError, prepare};
use super::{Routes, mount};
use crate::request_form::RequestFormError;
use crate::routes::tests::{router, state_for};
use axum::body::{Body, to_bytes};
use axum::http::HeaderValue;
use axum::http::{Request, StatusCode};
use axum::{Extension, Router};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::api_boundaries::ApiLimitError;
use betterlite_core::api::request_body::RequestBodyError;
use betterlite_core::operation::video_edit::Job;
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
use rstest::rstest;
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

const BODY: &str =
    r#"{"video":{"id":"video_1"},"model":"cinema","prompt":"paint","seconds":"005"}"#;
const MIME: &str = "multipart/form-data; boundary=clip";

async fn finish(server: Serving) -> Result<Captured, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap()
}

fn config_for(base: &str) -> Config {
    let source = format!(
        "general_settings: {{master_key: sk-test}}\nrouter_settings: {{num_retries: 0}}\nmodel_list:\n  - model_name: cinema\n    litellm_params: {{model: openai/sora-2, api_base: '{base}', api_key: sk-upstream}}\n    model_info: {{id: film}}"
    );
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(&source)
    .unwrap()
}

fn configured(base: &str) -> Arc<ServerState> {
    let state = state_for(&config_for(base));
    assert!(
        state
            .shared
            .router
            .install_from_config(&state.config, false, RouterConstruction::default())
            .unwrap()
    );
    state
}

fn app(base: &str) -> Router {
    let state = configured(base);
    router(state, Router::new(), Router::new()).layer(Extension(TaskTracker::new()))
}
fn post(path: &str, body: &str) -> Request<Body> {
    Request::post(path)
        .header("authorization", "Bearer sk-test")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

#[rstest]
#[case::edit("/videos/edits", "edits")]
#[case::edit_v1("/v1/videos/edits", "edits")]
#[case::extension("/videos/extensions", "extensions")]
#[case::extension_v1("/v1/videos/extensions", "extensions")]
#[tokio::test]
async fn route_aliases(#[case] path: &str, #[case] endpoint: &str) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"id":"job","object":"video","status":"queued"}"#,
    );
    let provider = serve(answer, Duration::ZERO).unwrap();
    let gateway = app(&format!("http://{}", provider.address));
    let response = gateway.clone().oneshot(post(path, BODY)).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{body:?}");
    let data: JsonValue = serde_json::from_slice(&body).unwrap();
    assert_eq!(data.get("status").unwrap(), "queued");
    assert_eq!(data.get("model").unwrap(), "cinema");
    let sent = finish(provider).await.unwrap();
    assert!(sent.line.contains(&format!("POST /videos/{endpoint} ")));
    let payload: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(payload.pointer("/video/id").unwrap(), "video_1");
    assert_eq!(payload.get("prompt").unwrap(), "paint");
    let seconds = payload.get("seconds").and_then(JsonValue::as_str);
    assert_eq!(seconds, (endpoint == "extensions").then_some("005"));
    let get = Request::get(path)
        .header("authorization", "Bearer sk-test")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        gateway.clone().oneshot(get).await.unwrap().status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        gateway
            .oneshot(post("/openai/v1/videos/edits", BODY))
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[rstest]
#[case::file("; filename=\"clip.mov\"", "abc", "", true)]
#[case::empty("; filename=\"clip.mov\"", "", "", false)]
#[case::text("", "ref", "ref", false)]
fn edit_route_behavior(
    #[case] suffix: &str,
    #[case] value: &str,
    #[case] id: &str,
    #[case] file: bool,
) {
    let body = format!(
        "--clip\r\nContent-Disposition: form-data; name=\"video\"{suffix}\r\n\r\n{value}\r\n--clip--\r\n"
    );
    let (parts, ()) = Request::post("/videos/edits")
        .header("content-type", MIME)
        .body(())
        .unwrap()
        .into_parts();
    let args = prepare(&parts, body.as_bytes(), Job::Edit, None).unwrap();
    assert_eq!(args.fields.get("video_id").unwrap(), id);
    assert!(!args.fields.contains_key("video"));
    assert_eq!(args.uploads.len(), usize::from(file));
    if file {
        let upload = args.uploads.first().unwrap();
        assert_eq!(upload.filename, "clip.mov");
        assert_eq!(upload.bytes, b"abc");
    }
    let extension = prepare(&parts, body.as_bytes(), Job::Extension, None).unwrap();
    assert!(extension.uploads.is_empty());
    assert_eq!(extension.fields.get("video_id").unwrap(), id);
}

#[rstest]
#[case::object(r#"{"id":"one"}"#, "one")]
#[case::encoded(r#""{\"id\":\"two\"}""#, "two")]
#[case::plain(r#""three""#, "three")]
#[case::number("42", "")]
#[case::null("null", "")]
fn extension_route_behavior(#[case] video: &str, #[case] expected: &str) {
    let body = format!(r#"{{"video":{video},"prompt":"go","seconds":"005"}}"#);
    let (parts, ()) = Request::post("/videos/extensions")
        .body(())
        .unwrap()
        .into_parts();
    let args = prepare(&parts, body.as_bytes(), Job::Extension, None).unwrap();
    assert_eq!(args.fields.get("video_id").unwrap(), expected);
    assert!(!args.fields.contains_key("video"));
    assert_eq!(args.fields.get("prompt").unwrap(), "go");
    assert_eq!(args.fields.get("seconds").unwrap(), "005");
}

#[rstest]
#[case::header("head", "query", "body", "head")]
#[case::query("", "query", "body", "query")]
#[case::body("", "", "body", "body")]
#[case::extra("", "", "", "extra")]
#[case::json_extra("", "", "", "json")]
#[case::decoded("", "", "", "decoded")]
#[case::default("", "", "", "openai")]
fn provider_pick_behavior(
    #[case] header: &str,
    #[case] query: &str,
    #[case] body: &str,
    #[case] expected: &str,
) {
    let (parts, ()) = Request::post(format!("/videos/edits?custom_llm_provider={query}"))
        .header("custom-llm-provider", header)
        .body(())
        .unwrap()
        .into_parts();
    let extra = match expected {
        "decoded" | "openai" => "null",
        "json" => r#""{\"custom_llm_provider\":\"json\"}""#,
        _ => r#"{"custom_llm_provider":"extra"}"#,
    };
    let video = if expected == "openai" {
        "plain".to_owned()
    } else {
        encode_video_id_with_provider("v", "decoded", Some("film"))
    };
    let source = format!(
        r#"{{"video":"{video}","model":"old","extra_body":{extra},"custom_llm_provider":"{body}"}}"#
    );
    let resolve = |id: &str| {
        assert_eq!(id, "film");
        Some(String::from("cinema"))
    };
    let args = prepare(&parts, source.as_bytes(), Job::Edit, Some(&resolve)).unwrap();
    assert_eq!(args.fields.get("custom_llm_provider").unwrap(), expected);
    assert_eq!(
        args.fields.get("model").unwrap(),
        if expected == "openai" {
            "old"
        } else {
            "cinema"
        }
    );
}

#[rstest]
#[case::unresolved("film")]
#[case::empty_id("")]
fn unchanged_model(#[case] model: &str) {
    let (parts, ()) = Request::post("/videos/extensions")
        .body(())
        .unwrap()
        .into_parts();
    let video = encode_video_id_with_provider("v", "openai", Some(model));
    let source = format!(r#"{{"video":"{video}","model":"old"}}"#);
    let resolve = |key: &str| {
        assert_eq!(key, "film");
        Some(String::new())
    };
    let empty = prepare(&parts, source.as_bytes(), Job::Edit, Some(&resolve)).unwrap();
    assert_eq!(empty.fields.get("model").unwrap(), "old");
    let absent = prepare(&parts, source.as_bytes(), Job::Edit, None).unwrap();
    assert_eq!(absent.fields.get("model").unwrap(), "old");
}

// Supply the authenticated context so B052 cannot reject malformed JSON before the route reads it.
fn authenticated_routes(base: &str) -> Router {
    let server = state_for(&config_for(base));
    mount(Routes {
        step: pre_call_step(&server),
        users: Arc::new(UserRouterSource {
            state: Arc::clone(&server),
        }),
        server,
        router: None,
    })
    .layer(Extension(master_caller()))
}

#[rstest]
#[case::malformed(r#"{"prompt":"#, "application/json", Some("request_body"))]
#[case::bad_reference(r#"{"video":{"id":42}}"#, "application/json", None)]
#[case::missing_prompt(r#"{"video":"ref","model":"cinema"}"#, "application/json", None)]
#[case::unsupported(
    r#"{"custom_llm_provider":"unknown","prompt":"go"}"#,
    "application/json",
    None
)]
#[case::provider(BODY, "application/json", None)]
#[case::malformed_form("--clip--\r\n", "multipart/form-data; boundary=", Some("request_body"))]
#[tokio::test]
async fn error_envelopes(
    #[case] body: &str,
    #[case] mime: &'static str,
    #[case] param: Option<&str>,
) {
    let server = serve(
        reply("400 Bad Request", &[], r#"{"error":{"message":"bad"}}"#),
        Duration::ZERO,
    )
    .unwrap();
    let base = format!("http://{}", server.address);
    let gateway = if param.is_some() {
        authenticated_routes(&base)
    } else {
        app(&base)
    };
    let mut request = post("/v1/videos/edits", body);
    request
        .headers_mut()
        .insert("content-type", HeaderValue::from_static(mime));
    let response = gateway.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(response.headers().contains_key("x-litellm-call-id"));
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let data: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(data.pointer("/error/code").unwrap(), "400");
    assert_eq!(
        data.pointer("/error/type").unwrap(),
        "invalid_request_error"
    );
    assert_eq!(
        data.pointer("/error/param").unwrap(),
        &JsonValue::from(param)
    );
    if body == BODY {
        assert!(finish(server).await.unwrap().line.contains("/videos/edits"));
    } else {
        assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
    }
}

#[test]
fn wrapped_body_limit_preserves_facts() {
    let limit = RequestBodyError::Limit(ApiLimitError::JsonTooLarge {
        observed: 2,
        limit: 1,
    });
    let facts = limit.facts();
    let error = InputError::Form(RequestFormError::RequestBody(limit));
    let failure = error.exception();
    assert_eq!(failure.code, facts.status.to_string());
    assert_eq!(failure.error_type, facts.error_type);
    assert_eq!(failure.param.as_deref(), Some(facts.param));
    assert_eq!(failure.openai_code.as_deref(), Some(facts.code));
}

#[test]
fn unreadable_bytes_leave_the_body_empty() {
    let (parts, _body) = post("/videos/edits", "").into_parts();
    let args = prepare(&parts, &[0xff_u8], Job::Edit, None).unwrap();
    assert_eq!(args.fields.get("video_id").unwrap(), "");
    assert_eq!(args.fields.get("custom_llm_provider").unwrap(), "openai");
    assert!(!args.fields.contains_key("prompt"));
}

#[rstest]
#[case::edit("/videos/edits")]
#[case::edit_v1("/v1/videos/edits")]
#[case::extension("/videos/extensions")]
#[case::extension_v1("/v1/videos/extensions")]
#[tokio::test]
async fn auth_failures(#[case] path: &str) {
    let server = serve(reply("200 OK", &[], "{}"), Duration::ZERO).unwrap();
    let gateway = app(&format!("http://{}", server.address));
    let mut missing = post(path, BODY);
    missing.headers_mut().remove("authorization");
    let denied = gateway.clone().oneshot(missing).await.unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let bytes = to_bytes(denied.into_body(), 8192).await.unwrap();
    let data: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(data.pointer("/error/type").unwrap(), "auth_error");
    let wrong = Request::post(path)
        .header("authorization", "Bearer sk-wrong")
        .body(Body::from(BODY))
        .unwrap();
    let refused = gateway.oneshot(wrong).await.unwrap();
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let rejected = to_bytes(refused.into_body(), 8192).await.unwrap();
    let error: JsonValue = serde_json::from_slice(&rejected).unwrap();
    assert_eq!(error.pointer("/error/type").unwrap(), "no_db_connection");
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[tokio::test]
async fn named_file_reaches_openai() {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"id":"job","object":"video","status":"queued"}"#,
    );
    let provider = serve(answer, Duration::ZERO).unwrap();
    let gateway = app(&format!("http://{}", provider.address));
    let form = concat!(
        "--clip\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\ncinema\r\n",
        "--clip\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\npaint\r\n",
        "--clip\r\nContent-Disposition: form-data; name=\"video\"; filename=\"clip.mov\"\r\n",
        "Content-Type: video/quicktime\r\n\r\noriginal bytes\r\n--clip--\r\n"
    );
    let mut request = post("/videos/edits", form);
    request
        .headers_mut()
        .insert("content-type", HeaderValue::from_static(MIME));
    let response = gateway.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = finish(provider).await.unwrap();
    assert!(sent.head.contains("sk-upstream"));
    assert!(sent.body.contains("name=\"video\"; filename=\"clip.mov\""));
    assert!(sent.body.contains("\r\n\r\noriginal bytes\r\n"));
}

#[tokio::test]
async fn decoded_model_selects_deployment() {
    let provider = edit_provider();
    let gateway = app(&format!("http://{}", provider.address));
    let video = encode_video_id_with_provider("ref", "openai", Some("film"));
    let data = format!(r#"{{"model":"wrong","prompt":"paint","video":"{video}"}}"#);
    let response = gateway
        .oneshot(post("/v1/videos/edits", &data))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let video_reply: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(video_reply.get("model").unwrap(), "cinema");
    let sent = finish(provider).await.unwrap();
    let payload: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(payload.pointer("/video/id").unwrap(), "ref");
}

fn edit_provider() -> Serving {
    serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            r#"{"id":"job","object":"video","status":"queued"}"#,
        ),
        Duration::ZERO,
    )
    .unwrap()
}

fn edit_catalog(blocked: bool) -> (Router, Serving, VideoRuntime) {
    let provider = edit_provider();
    let config = config_for(&format!("http://{}", provider.address));
    let server = state_for(&config);
    let mut parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    let info = &mut parts.entries.first_mut().unwrap().model_info;
    info.insert("blocked".to_owned(), Json::Bool(blocked));
    info.insert("team_id".to_owned(), Json::Text("team".to_owned()));
    info.insert(
        "team_public_model_name".to_owned(),
        Json::Text("private".to_owned()),
    );
    assert!(
        server
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    let runtime = VideoRuntime::build(&server).unwrap().unwrap();
    let app = mount(Routes {
        step: pre_call_step(&server),
        users: Arc::new(UserRouterSource {
            state: Arc::clone(&server),
        }),
        server,
        router: Some(Ok(runtime.clone())),
    });
    (app, provider, runtime)
}

#[rstest]
#[case::internal("cinema", true)]
#[case::team_public("private", false)]
#[tokio::test]
async fn blocked_edit(#[case] model: &str, #[case] blocked_without_team: bool) {
    let (app, provider, runtime) = edit_catalog(true);
    assert_eq!(runtime.view.all_blocked(model, None), blocked_without_team);
    assert!(runtime.view.all_blocked(model, Some("team")));
    let mut call = post("/videos/edits", &BODY.replace("cinema", model));
    call.extensions_mut()
        .insert(caller_through_key_stage(r#"{"team_id":"team"}"#));
    let response = app.oneshot(call).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body.pointer("/error/type").unwrap(), "permission_error");
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
    assert_eq!(body.pointer("/error/code").unwrap(), "403");
    assert!(matches!(
        finish(provider).await,
        Err(FixtureError::NoRequest)
    ));
}

#[rstest]
#[case::owner("team", true)]
#[case::other("other", false)]
#[tokio::test]
async fn catalog_distinguishes_models(#[case] team: &str, #[case] visible: bool) {
    let (app, provider, runtime) = edit_catalog(false);
    assert_eq!(
        runtime.view.map_team_model("private", team).is_some(),
        visible
    );
    let mut call = post("/videos/edits", &BODY.replace("cinema", "private"));
    call.extensions_mut()
        .insert(caller_through_key_stage(&format!(
            r#"{{"team_id":"{team}"}}"#
        )));
    let response = app.oneshot(call).await.unwrap();
    assert_eq!(response.status().is_success(), visible);
    if visible {
        assert!(finish(provider).await.unwrap().head.contains("sk-upstream"));
    } else {
        assert!(matches!(
            finish(provider).await,
            Err(FixtureError::NoRequest)
        ));
    }
}

#[rstest]
#[case::edit("edits")]
#[case::extension("extensions")]
#[tokio::test]
async fn private_model(#[case] endpoint: &str) {
    let provider = edit_provider();
    let mut config = config_for(&format!("http://{}", provider.address));
    config.model_list.first_mut().unwrap().litellm_params.model = Some("private-sora".to_owned());
    config.sections.provider_resolution.deployments = vec![Some("openai".to_owned())];
    let state = state_for(&config);
    assert!(state.shared.router.install(video_router(&config)));
    let app = router(state, Router::new(), Router::new()).layer(Extension(TaskTracker::new()));
    let response = app
        .oneshot(post(&format!("/videos/{endpoint}"), BODY))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let sent = finish(provider).await.unwrap();
    assert_eq!(sent.line, format!("POST /videos/{endpoint} HTTP/1.1"));
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-upstream")
    );
}

#[rstest]
#[case::deployment("openai/sora-2")]
#[case::identifier("film")]
#[tokio::test]
async fn deployment_routes(#[case] model: &str) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"id":"job","object":"video","status":"queued"}"#,
    );
    let provider = serve(answer, Duration::ZERO).unwrap();
    let gateway = app(&format!("http://{}", provider.address));
    let response = gateway
        .oneshot(post("/videos/edits", &BODY.replace("cinema", model)))
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
    assert_eq!(status, StatusCode::OK, "{bytes:?}");
    let sent = finish(provider).await.unwrap();
    assert!(sent.head.contains("sk-upstream"));
}

async fn session(server: Arc<ServerState>) -> Session {
    let caller = CallerView::from_principal(&master_caller().principal).unwrap();
    let (parts, _body) = post("/v1/videos/edits", BODY).into_parts();
    let mut data = serde_json::from_str::<Object>(BODY).unwrap();
    data.insert("custom_llm_provider".to_owned(), JsonValue::from("openai"));
    let prepared = pre_call_step(&server)
        .pre_call(PreCallInput {
            data,
            request: &parts,
            key: &caller.key,
            route_type: RouteType::VideoEdit,
            version: Some(env!("CARGO_PKG_VERSION")),
            model: None,
            skip_guardrails: false,
        })
        .await
        .unwrap();
    Session {
        server,
        deployment: None,
        filename: None,
        logging: Arc::new(Mutex::new(prepared.logging)),
    }
}

#[tokio::test]
async fn sdk_keeps_logging_state() {
    let request = session(state_for(&config_for("https://example.test"))).await;
    assert!(VideoEditConfigLookup::video_config(&request, &VideoConfigTag::Azure).is_none());
    assert!(
        VideoExtensionConfigLookup::video_config(&request, &VideoConfigTag::RunwayMl).is_none()
    );
    let call = VideoPreCall {
        input: "video request logged",
        api_key: "",
        complete_input_dict: &Params::new(),
        api_base: "https://example.test/videos",
        headers: &Headers::new(),
        video_id: "ref",
    };
    request.pre_call(&call).unwrap();
    let logged = request.logging_object();
    assert_eq!(
        logged.model_call_details.get("input"),
        Some(&Json::Text(call.input.to_owned()))
    );
    assert!(
        logged
            .model_call_details
            .contains_key("api_call_start_time")
    );
}

struct Hooks {
    reject: bool,
}

impl ProxyHooks for Hooks {
    fn pre_call_hook<'call>(
        &'call self,
        call: PreCall<'call>,
    ) -> BoxFuture<'call, Result<Option<Object>, ProxyHookError>> {
        let mut data = call.data;
        if let Some(fields) = data.as_mut() {
            fields.insert("model".to_owned(), JsonValue::from("film"));
        }
        Box::pin(async move { Ok(data) })
    }

    fn during_call_hook<'call>(
        &'call self,
        call: DuringCall<'call>,
    ) -> BoxFuture<'call, Result<(), ProxyHookError>> {
        assert_eq!(call.call_type.name(), "avideo_edit");
        assert_eq!(call.data.get("video_id").unwrap(), "video_1");
        assert_eq!(call.data.get("custom_llm_provider").unwrap(), "openai");
        assert!(!call.data.contains_key("video"));
        Box::pin(async move {
            if self.reject {
                return Err(ProxyHookError::Http {
                    status: 403,
                    detail: "denied".to_owned(),
                });
            }
            Ok(())
        })
    }

    fn post_call_success_hook<'call>(
        &'call self,
        call: SuccessCall<'call>,
    ) -> BoxFuture<'call, Result<JsonValue, ProxyHookError>> {
        Box::pin(async move { Ok(call.response) })
    }

    fn post_call_failure_hook<'call>(
        &'call self,
        _input: FailureHookInput<'call>,
    ) -> BoxFuture<'call, Option<HttpException>> {
        Box::pin(async { None })
    }

    fn post_call_response_headers_hook<'call>(
        &'call self,
        _call: HeadersCall<'call>,
    ) -> BoxFuture<'call, BTreeMap<String, String>> {
        Box::pin(async {
            BTreeMap::from([
                ("x-video-hook".to_owned(), "checked".to_owned()),
                ("set-cookie".to_owned(), "unsafe".to_owned()),
            ])
        })
    }

    fn set_prompt_templates(&self, _templates: Arc<dyn PromptTemplates>) {}
}

#[rstest]
#[case::success(false, StatusCode::OK)]
#[case::denied(true, StatusCode::FORBIDDEN)]
#[tokio::test]
async fn hook_headers(#[case] reject: bool, #[case] status: StatusCode) {
    let answer = reply(
        "200 OK",
        &[("content-type", "application/json")],
        r#"{"id":"job","object":"video","status":"queued","model":"sora-2"}"#,
    );
    let server = serve(answer, Duration::ZERO).unwrap();
    let state = configured(&format!("http://{}", server.address));
    install_hooks_service(&state.shared.proxy_logging, Arc::new(Hooks { reject }));
    let gateway = router(state, Router::new(), Router::new()).layer(Extension(TaskTracker::new()));
    let response = gateway.oneshot(post("/videos/edits", BODY)).await.unwrap();
    assert_eq!(response.status(), status);
    assert_eq!(response.headers().get("x-video-hook").unwrap(), "checked");
    assert!(!response.headers().contains_key("set-cookie"));
    if reject {
        assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
    } else {
        let bytes = to_bytes(response.into_body(), 8192).await.unwrap();
        let data: JsonValue = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(data.get("model").unwrap(), "cinema");
        finish(server).await.unwrap();
    }
}
