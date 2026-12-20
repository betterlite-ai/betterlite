#![cfg(test)]

mod azure;
use super::{Routes, sdk};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::proxy_router::router::ProxyRouter;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_body::{ParsedBody, RequestBodyInput};
use betterlite_core::api::video_router_calls::calls::VideoRouterError;
use betterlite_core::api::video_router_calls::route::VideoRouteView as _;
use betterlite_core::dispatch::log::TracingCallLog;
use betterlite_core::dispatch::{Dispatch, NoRules};
use betterlite_models::decisions::Json;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use betterlite_server_base::auth_context::testing::master_caller;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Method, Request, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::request_body::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::Config;
use betterlite_http::proxy::multipart::{MultipartPart, encode};
use betterlite_http_fixture::error::FixtureError;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::openai_video_identifiers::ids::encode_character_id;
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::input::{self, Resolver};
use crate::routes::router;
use crate::routes::tests::{empty_config, state_for};

const HERO: &str = r#"{"id":"char_abc","object":"character","created_at":12,"name":"hero"}"#;
const CREATE: &str = "/v1/videos/characters";
const GET: &str = "/videos/characters/char_9";
const FORM: &str = "multipart/form-data; boundary=movie";
const KEY: &str = "Bearer sk-test";
const PROVIDER: &str = "custom_llm_provider";

fn gateway(status: &str, body: &str) -> (Router, Serving) {
    deployment_gateway(status, body, "openai/sora-2", "/v1")
}

fn deployment_gateway(status: &str, body: &str, model: &str, suffix: &str) -> (Router, Serving) {
    configured_gateway(status, body, model, suffix, "api_key: sk-upstream")
}

fn configured_gateway(
    status: &str,
    body: &str,
    model: &str,
    suffix: &str,
    credential: &str,
) -> (Router, Serving) {
    let upstream = serve(
        reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap();
    let source = format!(
        "general_settings: {{master_key: sk-test, completion_model: m1}}
model_list:
  - model_name: m1
    litellm_params: {{model: {model}, api_base: 'http://{}{suffix}', {credential}}}
    model_info: {{id: dep1}}",
        upstream.address
    );
    let mut lookup = BTreeMap::new();
    if credential == "api_key: null" {
        lookup.insert("AZURE_AD_TOKEN".to_owned(), "ambient".to_owned());
    }
    let config = ConfigLoader { lookup }.load(&source).unwrap();
    let server = state_for(&config);
    let hooks = Arc::new(RecordingProxyHooks::default());
    hooks.set_headers(BTreeMap::from([
        ("x-character-hook".to_owned(), "ran".to_owned()),
        ("content-length".to_owned(), "1".to_owned()),
    ]));
    install_hooks_service(&server.shared.proxy_logging, hooks);
    (router(server, Router::new(), Router::new()), upstream)
}

async fn finish(server: Serving) -> Result<Captured, FixtureError> {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap()
}

fn form(fields: &[(&str, &str)], video: bool) -> Vec<u8> {
    let mut parts: Vec<_> = fields
        .iter()
        .map(|(name, value)| MultipartPart {
            name: (*name).to_owned(),
            file_name: None,
            content_type: None,
            data: value.as_bytes().to_vec(),
        })
        .collect();
    if video {
        parts.push(MultipartPart {
            name: "video".to_owned(),
            file_name: Some("star.mp4".to_owned()),
            content_type: Some("video/mp4".to_owned()),
            data: b"movie bytes".to_vec(),
        });
    }
    encode("movie", &parts).unwrap()
}

fn request(method: Method, path: &str) -> Request<Body> {
    let builder = Request::builder()
        .method(method.clone())
        .uri(path)
        .header("authorization", KEY);
    if method == Method::POST {
        return builder
            .header("content-type", FORM)
            .body(Body::from(form(&[("name", "hero")], true)))
            .unwrap();
    }
    builder.body(Body::empty()).unwrap()
}

async fn send(app: Router, call: Request<Body>, status: StatusCode) -> (HeaderMap, JsonValue) {
    let (parts, stream) = app.oneshot(call).await.unwrap().into_parts();
    let bytes = to_bytes(stream, 65_536).await.unwrap();
    assert_eq!(parts.status, status, "{bytes:?}");
    (parts.headers, serde_json::from_slice(&bytes).unwrap())
}

#[rstest]
#[case::post(Method::POST, CREATE, "POST /v1/videos/characters")]
#[case::post_short(Method::POST, "/videos/characters", "POST /v1/videos/characters")]
#[case::get(
    Method::GET,
    "/v1/videos/characters/char_1",
    "GET /v1/videos/characters/char_1"
)]
#[case::content(
    Method::GET,
    "/videos/characters/content",
    "GET /v1/videos/characters/content"
)]
#[case::get_short(
    Method::GET,
    "/videos/characters/char_1",
    "GET /v1/videos/characters/char_1"
)]
#[tokio::test]
async fn character_route_aliases(
    #[case] method: Method,
    #[case] path: &str,
    #[case] expected: &str,
) {
    let (app, server) = gateway("200 OK", HERO);
    let (headers, body) = send(app, request(method.clone(), path), StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(HERO).unwrap());
    assert!(headers.contains_key("x-litellm-call-id"));
    assert_eq!(headers.get("x-character-hook").unwrap(), "ran");
    assert_eq!(
        headers.get("x-litellm-version").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    let wire = finish(server).await.unwrap();
    assert_eq!(wire.line, format!("{expected} HTTP/1.1"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-upstream")
    );
    if method == Method::POST {
        assert!(wire.body.contains("filename=\"star.mp4\""));
        assert!(wire.body.contains("\r\n\r\nmovie bytes\r\n"));
        assert!(wire.body.contains("\r\n\r\nhero\r\n"));
    }
}

#[rstest]
#[case::get(Method::GET, CREATE, 405)]
#[case::post(Method::POST, GET, 405)]
#[case::openai(Method::POST, "/openai/v1/videos/characters", 404)]
#[tokio::test]
async fn wrong_method(#[case] method: Method, #[case] path: &str, #[case] status: u16) {
    let (app, server) = gateway("200 OK", HERO);
    assert_eq!(
        app.oneshot(request(method, path)).await.unwrap().status(),
        status
    );
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

#[rstest]
#[case::video("video")]
#[case::name("name")]
#[tokio::test]
async fn create_form_validation(#[case] missing: &str) {
    let (app, server) = gateway("200 OK", HERO);
    let mut call = request(Method::POST, CREATE);
    *call.body_mut() = Body::from(if missing == "name" {
        form(&[], true)
    } else {
        form(&[("name", "hero")], false)
    });
    let (_, body) = send(app, call, StatusCode::UNPROCESSABLE_ENTITY).await;
    assert_eq!(
        body.pointer("/detail/0/type"),
        Some(&JsonValue::from("missing"))
    );
    assert_eq!(
        body.pointer("/detail/0/loc/0"),
        Some(&JsonValue::from("body"))
    );
    assert_eq!(
        body.pointer("/detail/0/loc/1"),
        Some(&JsonValue::from(missing))
    );
    assert!(matches!(finish(server).await, Err(FixtureError::NoRequest)));
}

fn intake(header: &str, query: &str, fields: &[(&str, &str)]) -> input::Input {
    let (parts, ()) = Request::post(format!("{CREATE}?custom_llm_provider={query}"))
        .header("custom-llm-provider", header)
        .header("content-type", FORM)
        .body(())
        .unwrap()
        .into_parts();
    let mut all = fields.to_vec();
    all.push(("name", "hero"));
    input::create(&parts, &form(&all, true)).unwrap()
}

#[rstest]
#[case::header("azure", "vertex_ai", "openai", "anthropic", "azure")]
#[case::query("", "vertex_ai", "openai", "anthropic", "vertex_ai")]
#[case::form("", "", "openai", "anthropic", "openai")]
#[case::extra("", "", "", "anthropic", "anthropic")]
#[case::default("", "", "", "", "openai")]
fn create_provider_precedence(
    #[case] header: &str,
    #[case] query: &str,
    #[case] field: &str,
    #[case] extra: &str,
    #[case] expected: &str,
) {
    let nested = format!(r#"{{"custom_llm_provider":"{extra}"}}"#);
    let input = intake(header, query, &[(PROVIDER, field), ("extra_body", &nested)]);
    assert_eq!(input.data.get(PROVIDER), Some(&JsonValue::from(expected)));
}

#[test]
fn create_target_model() {
    let plain = intake("", "", &[]);
    assert!(!plain.data.contains_key("model"));
    assert_eq!(plain.data.get(PROVIDER), Some(&JsonValue::from("openai")));
    assert!(plain.encoding.is_none());
    let empty = intake("", "", &[("target_model_names", "")]);
    assert!(!empty.data.contains_key("model"));
    assert!(empty.encoding.is_none());
    let targets = ("target_model_names", "m1, m2");
    let explicit = intake("", "", &[targets, ("model", "chosen")]);
    assert_eq!(explicit.data.get("model"), Some(&JsonValue::from("chosen")));
    let chosen = intake("", "", &[targets]);
    assert_eq!(chosen.data.get("model"), Some(&JsonValue::from("m1")));
    let mut body: Object = serde_json::from_str(HERO).unwrap();
    chosen
        .encoding
        .unwrap()
        .apply(&mut body, &Object::new())
        .unwrap();
    assert_eq!(
        body.get("id"),
        Some(&JsonValue::from(encode_character_id(
            "char_abc",
            "openai",
            Some("m1")
        )))
    );
    check_hidden(&explicit);
}

fn check_hidden(explicit: &input::Input) {
    let hidden =
        serde_json::from_str(r#"{"custom_llm_provider":"azure","model_id":"dep1"}"#).unwrap();
    let mut other: Object = serde_json::from_str(HERO).unwrap();
    explicit
        .encoding
        .as_ref()
        .unwrap()
        .apply(&mut other, &hidden)
        .unwrap();
    assert_eq!(
        other.get("id"),
        Some(&JsonValue::from(encode_character_id(
            "char_abc",
            "azure",
            Some("dep1")
        )))
    );
}

struct Catalog;
impl Resolver for Catalog {
    fn resolve(&self, id: &str) -> Option<String> {
        match id {
            "dep1" => Some("m1".to_owned()),
            "empty" => Some(String::new()),
            _ => None,
        }
    }
}
#[test]
fn get_id_decoding() {
    let parts = Request::get(GET).body(()).unwrap().into_parts().0;
    let id = encode_character_id("char_abc", "openai", Some("dep1"));
    let decoded = input::get(&Settings::default(), &parts, &[], &id, Some(&Catalog)).unwrap();
    assert_eq!(decoded.data.get("model"), Some(&JsonValue::from("m1")));
    assert_eq!(
        decoded.data.get("character_id"),
        Some(&JsonValue::from("char_abc"))
    );
    assert_eq!(decoded.data.get(PROVIDER), Some(&JsonValue::from("openai")));
    assert!(
        !input::get(&Settings::default(), &parts, &[], &id, None)
            .unwrap()
            .data
            .contains_key("model")
    );
    let plain = input::get(&Settings::default(), &parts, &[], "char_9", Some(&Catalog)).unwrap();
    assert_eq!(
        plain.data.get("character_id"),
        Some(&JsonValue::from("char_9"))
    );
    assert_eq!(plain.data.get(PROVIDER), Some(&JsonValue::from("openai")));
    assert!(!plain.data.contains_key("model"));
    assert!(plain.encoding.is_none());
    let bad = input::get(&Settings::default(), &parts, &[], "character_!!!", None).unwrap();
    assert_eq!(
        bad.data.get("character_id"),
        Some(&JsonValue::from("character_!!!"))
    );
    assert!(bad.encoding.is_some());
}

#[rstest]
#[case::header("azure", "vertex_ai", "anthropic", "azure")]
#[case::query("", "vertex_ai", "anthropic", "vertex_ai")]
#[case::body("", "", "anthropic", "anthropic")]
#[case::id("", "", "", "gemini")]
fn get_provider_precedence(
    #[case] header: &str,
    #[case] query: &str,
    #[case] field: &str,
    #[case] expected: &str,
) {
    let parts = Request::get(format!("{GET}?custom_llm_provider={query}"))
        .header("custom-llm-provider", header)
        .body(())
        .unwrap()
        .into_parts()
        .0;
    let id = encode_character_id("char_abc", "gemini", Some("dep1"));
    let body = format!(r#"{{"custom_llm_provider":"{field}","model":"ignored"}}"#);
    let input = input::get(&Settings::default(), &parts, body.as_bytes(), &id, None).unwrap();
    assert_eq!(input.data.get(PROVIDER), Some(&JsonValue::from(expected)));
    assert!(!input.data.contains_key("model"));
    let mut response: Object = serde_json::from_str(HERO).unwrap();
    input
        .encoding
        .unwrap()
        .apply(&mut response, &Object::new())
        .unwrap();
    assert_eq!(response.get("id"), Some(&JsonValue::from(id)));
}

#[rstest]
#[case::deployment("dep1", Some("m1"))]
#[case::missing("missing", None)]
#[case::empty("empty", None)]
#[case::no_model("", None)]
fn get_response_encoding(#[case] model: &str, #[case] expected: Option<&str>) {
    let parts = Request::get(GET).body(()).unwrap().into_parts().0;
    let id = encode_character_id("char_abc", "openai", Some(model));
    let input = input::get(&Settings::default(), &parts, &[], &id, Some(&Catalog)).unwrap();
    assert_eq!(
        input.data.get("model").and_then(JsonValue::as_str),
        expected
    );
    let mut body: Object = serde_json::from_str(HERO).unwrap();
    let hidden =
        serde_json::from_str(r#"{"custom_llm_provider":"azure","model_id":"other"}"#).unwrap();
    input.encoding.unwrap().apply(&mut body, &hidden).unwrap();
    assert_eq!(body.get("id"), Some(&JsonValue::from(id)));
}

#[rstest]
#[case::create(Method::POST, CREATE, "400 Bad Request", StatusCode::BAD_REQUEST)]
#[case::get(Method::GET, GET, "404 Not Found", StatusCode::NOT_FOUND)]
#[tokio::test]
async fn character_error_envelopes(
    #[case] method: Method,
    #[case] path: &str,
    #[case] status: &str,
    #[case] expected: StatusCode,
) {
    let (app, server) = gateway(status, r#"{"error":{"message":"no character"}}"#);
    let mut missing = request(method.clone(), path);
    missing.headers_mut().remove("authorization");
    let (_, denial) = send(app.clone(), missing, StatusCode::UNAUTHORIZED).await;
    assert_eq!(
        denial.pointer("/error/type"),
        Some(&JsonValue::from("auth_error"))
    );
    let mut wrong = request(method.clone(), path);
    wrong
        .headers_mut()
        .insert("authorization", "Bearer sk-wrong".parse().unwrap());
    let (_, invalid) = send(app.clone(), wrong, StatusCode::BAD_REQUEST).await;
    assert_eq!(
        invalid.pointer("/error/type"),
        Some(&JsonValue::from("no_db_connection"))
    );
    verify_upstream_error(app, request(method, path), expected, server).await;
}

async fn verify_upstream_error(
    app: Router,
    call: Request<Body>,
    expected: StatusCode,
    server: Serving,
) {
    let (headers, body) = send(app, call, expected).await;
    assert!(headers.contains_key("x-litellm-call-id"));
    assert_eq!(headers.get("x-character-hook").unwrap(), "ran");
    assert_eq!(
        body.pointer("/error/type"),
        Some(&JsonValue::from("invalid_request_error"))
    );
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
    assert_eq!(
        body.pointer("/error/code"),
        Some(&JsonValue::from(expected.as_str()))
    );
    assert!(
        body.pointer("/error/message")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("no character")
    );
    finish(server).await.unwrap();
}

#[rstest]
#[case::create(Method::POST, CREATE)]
#[case::lookup(Method::GET, GET)]
fn cached_provider(#[case] method: Method, #[case] path: &str) {
    let (mut parts, ()) = Request::builder()
        .method(method.clone())
        .uri(path)
        .header("content-type", FORM)
        .body(())
        .unwrap()
        .into_parts();
    let data = BTreeMap::from([(PROVIDER.to_owned(), JsonValue::from("azure"))]);
    parts.extensions.insert(RequestBodyInput {
        method: method.to_string(),
        route_path: path.to_owned(),
        headers: BTreeMap::new(),
        query_params: BTreeMap::new(),
        body: Vec::new(),
        client_requested_model: None,
        cached_body: Some(ParsedBody::from_client_body(data)),
        form_fields: None,
    });
    let received = if method == Method::POST {
        input::create(&parts, &form(&[("name", "hero")], true)).unwrap()
    } else {
        input::get(&Settings::default(), &parts, &[], "char_9", None).unwrap()
    };
    assert_eq!(received.data.get(PROVIDER), Some(&JsonValue::from("azure")));
}

#[test]
fn wrong_upload_and_destination() {
    let parts = Request::post(CREATE)
        .header("content-type", FORM)
        .body(())
        .unwrap()
        .into_parts()
        .0;
    let bytes = form(&[("name", "hero")], true);
    let other = String::from_utf8(bytes)
        .unwrap()
        .replace("name=\"video\"", "name=\"image\"");
    assert_eq!(
        input::create(&parts, other.as_bytes())
            .unwrap_err()
            .status(),
        422
    );
    let destination = form(
        &[("name", "hero"), ("api_base", "https://example.org")],
        true,
    );
    assert_eq!(
        input::create(&parts, &destination).unwrap_err().status(),
        400
    );
}

#[rstest]
#[case::create(Method::POST)]
#[case::get(Method::GET)]
#[tokio::test]
async fn encoded_round_trip(#[case] method: Method) {
    let id = encode_character_id("char_abc", "openai", Some("dep1"));
    let call = if method == Method::POST {
        let mut upload = request(method, CREATE);
        *upload.body_mut() = Body::from(form(
            &[("name", "hero"), ("target_model_names", "m1, m2")],
            true,
        ));
        upload
    } else {
        request(method, &format!("{CREATE}/{id}"))
    };
    let (app, server) = gateway("200 OK", HERO);
    let (_, body) = send(app, call, StatusCode::OK).await;
    assert_eq!(body.get("id"), Some(&JsonValue::from(id)));
    let sent = finish(server).await.unwrap();
    if sent.line.starts_with("GET") {
        assert_eq!(sent.line, "GET /v1/videos/characters/char_abc HTTP/1.1");
    }
}

struct Inspect;
#[async_trait]
impl PreCall<UserAPIKeyAuth> for Inspect {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert_eq!(input.model, None);
        assert_eq!(input.version, Some(env!("CARGO_PKG_VERSION")));
        assert!(!input.skip_guardrails);
        assert_eq!(input.data.get(PROVIDER), Some(&JsonValue::from("azure")));
        let route = <&'static str>::from(input.route_type);
        if input.request.method == Method::POST {
            assert_eq!(route, "avideo_create_character");
            assert_eq!(input.data.get("model"), Some(&JsonValue::from("m1")));
        } else {
            assert_eq!(route, "avideo_get_character");
            assert!(!input.data.contains_key("model"));
        }
        Err(PreCallError {
            failure: PreCallFailure::Http {
                status: 409,
                detail: JsonValue::from("blocked"),
            },
            data: input.data,
        })
    }
}

fn for_test(parts: Option<RouterParts>) -> Routes {
    let server = state_for(&empty_config());
    Routes {
        server,
        pre_call: Arc::new(Inspect),
        standby: parts.map(|config| ProxyRouter::build(config).map(Arc::new)),
        dispatch: Dispatch::new(Vec::new(), Arc::new(NoRules), Arc::new(TracingCallLog)),
    }
}

#[rstest]
#[case::create(Method::POST, CREATE)]
#[case::get(Method::GET, GET)]
#[tokio::test]
async fn pre_call_denial(#[case] method: Method, #[case] path: &str) {
    let state = for_test(None);
    assert!(state.catalog().unwrap().is_none());
    let app = super::mount(state);
    let mut call = request(method, path);
    call.extensions_mut().insert(master_caller());
    call.headers_mut()
        .insert("custom-llm-provider", "azure".parse().unwrap());
    call.headers_mut()
        .insert("x-litellm-call-id", "my-call".parse().unwrap());
    if call.method() == Method::POST {
        *call.body_mut() = Body::from(form(
            &[("name", "hero"), ("target_model_names", "m1, m2")],
            true,
        ));
    }
    let (headers, body) = send(app, call, StatusCode::CONFLICT).await;
    assert_eq!(headers.get("x-litellm-call-id").unwrap(), "my-call");
    assert_eq!(body.pointer("/error/message").unwrap(), "blocked");
}

fn routing_config() -> Config {
    ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "model_list:
  - model_name: m1
    litellm_params: {model: openai/sora-2}
    model_info: {id: dep1}
  - model_name: m2
    litellm_params: {model: openai/sora-other}
    model_info: {id: dep2}",
    )
    .unwrap()
}

#[tokio::test]
async fn catalog_routing() {
    let config = routing_config();
    let server = state_for(&config);
    let normal = for_test(Some(RouterParts::from_config(&config, false)))
        .catalog()
        .unwrap()
        .unwrap();
    assert!(normal.is_recognized_model("m1"));
    assert!(!normal.is_recognized_model("m3"));
    assert!(normal.model_names_has("m1"));
    assert!(!normal.model_names_has("other"));
    assert_eq!(normal.resolve("dep1").as_deref(), Some("m1"));
    assert_eq!(normal.resolve("missing"), None);
    assert!(normal.deployment_names_has("openai/sora-2"));
    assert!(!normal.deployment_names_has("nobody"));
    assert!(!normal.pass_through_all_models());
    assert!(!normal.has_default_or_pattern());
    assert!(
        normal
            .choose(&server.executor, "dep1", None, false)
            .is_some()
    );
}

#[tokio::test]
async fn specific_and_blocked() {
    let config = routing_config();
    let server = state_for(&config);
    let mut parts = RouterParts::from_config(&config, false);
    let normal = for_test(Some(RouterParts::from_config(&config, false)))
        .catalog()
        .unwrap()
        .unwrap();
    let chosen = normal
        .choose(&server.executor, "openai/sora-2", None, true)
        .unwrap();
    assert_eq!(chosen.model_id, "dep1");
    assert!(
        normal
            .choose(&server.executor, "other", None, true)
            .is_none()
    );
    assert!(
        normal
            .choose(&server.executor, "unknown", None, false)
            .is_none()
    );
    parts.entries[0]
        .model_info
        .insert("blocked".to_owned(), Json::Bool(true));
    let blocked = for_test(Some(parts)).catalog().unwrap().unwrap();
    assert!(
        blocked
            .choose(&server.executor, "dep1", None, false)
            .is_none()
    );
}

#[tokio::test]
async fn team_catalog() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "model_list:
  - model_name: private
    litellm_params: {model: openai/sora-2}
    model_info: {id: dep1}
  - model_name: public-*
    litellm_params: {model: openai/sora-other}
    model_info: {id: dep2}",
    )
    .unwrap();
    let mut parts = RouterParts::from_config(&config, false);
    let info = &mut parts.entries[0].model_info;
    info.insert("team_id".to_owned(), Json::Text("t".to_owned()));
    info.insert(
        "team_public_model_name".to_owned(),
        Json::Text("team".to_owned()),
    );
    let catalog = for_test(Some(parts)).catalog().unwrap().unwrap();
    assert!(catalog.has_default_or_pattern());
    assert!(catalog.team_public_model_names_has("team"));
    assert!(!catalog.team_public_model_names_has("no"));
    assert_eq!(catalog.map_team_model("team", "t").as_deref(), Some("team"));
    assert_eq!(catalog.map_team_model("team", "other"), None);
    let server = state_for(&config);
    assert!(
        catalog
            .choose(&server.executor, "dep1", Some("other"), false)
            .is_none()
    );
}

#[rstest]
#[case::unsupported("gemini")]
#[case::unknown("invalid")]
#[case::unavailable("edenai")]
#[case::missing_base("hosted_vllm")]
#[case::azure_missing_base("azure")]
#[tokio::test]
async fn direct_rejection(#[case] provider: &str) {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load(
        "general_settings: {master_key: sk-test}
model_list:
  - model_name: m1
    litellm_params: {model: openai/sora-2}
    model_info: {id: dep1}",
    )
    .unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let mut call = request(Method::GET, GET);
    call.headers_mut()
        .insert("custom-llm-provider", provider.parse().unwrap());
    let (headers, body) = send(app, call, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert!(headers.contains_key("x-litellm-call-id"));
    assert_eq!(
        body.pointer("/error/type").unwrap(),
        "internal_server_error"
    );
    assert_eq!(body.pointer("/error/param"), Some(&JsonValue::Null));
    assert_eq!(body.pointer("/error/code").unwrap(), "500");
}

#[test]
fn hook_failure() {
    let error = ProxyHookError::Http {
        status: 429,
        detail: "busy".to_owned(),
    };
    let raised = super::reply::hook_error(error);
    assert_eq!(raised.code, "429");
    assert_eq!(raised.error_type, "rate_limit_error");
}

#[tokio::test]
async fn no_configured_router() {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("general_settings: {master_key: sk-test}")
    .unwrap();
    let app = router(state_for(&config), Router::new(), Router::new());
    let mut call = request(Method::GET, GET);
    call.headers_mut()
        .insert("custom-llm-provider", "invalid".parse().unwrap());
    let (_, body) = send(app, call, StatusCode::BAD_REQUEST).await;
    assert!(
        body.pointer("/error/message")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("/videos/characters")
    );
}

#[test]
fn idempotent_encoding() {
    let parts = Request::get(GET).body(()).unwrap().into_parts().0;
    let id = encode_character_id("char_abc", "openai", Some("dep1"));
    let encoded = encode_character_id("char_abc", "azure", Some("other"));
    let mut body = Object::new();
    body.insert("id".to_owned(), JsonValue::from(encoded.clone()));
    let answer = input::get(&Settings::default(), &parts, &[], &id, None).unwrap();
    answer
        .encoding
        .unwrap()
        .apply(&mut body, &Object::new())
        .unwrap();
    assert_eq!(body.get("id").unwrap(), &encoded);
}

#[rstest]
#[case::form(
    "application/x-www-form-urlencoded",
    "custom_llm_provider=azure",
    "azure"
)]
#[case::binary("application/x-protobuf", "custom_llm_provider=azure", "openai")]
#[case::json("application/json", r#"{"custom_llm_provider":"gemini"}"#, "gemini")]
fn lookup_media(#[case] media: &str, #[case] bytes: &str, #[case] provider: &str) {
    let (parts, ()) = Request::get(GET)
        .header("content-type", media)
        .body(())
        .unwrap()
        .into_parts();
    let settings = Settings::default();
    let input = input::get(&settings, &parts, bytes.as_bytes(), "char_9", None).unwrap();
    assert_eq!(input.data.get(PROVIDER).unwrap(), provider);
}

#[rstest]
#[case::invalid("invalid")]
#[case::list("[]")]
#[tokio::test]
async fn lookup_body_error(#[case] bytes: &str) {
    let (parts, ()) = Request::get(GET).body(()).unwrap().into_parts();
    let settings = Settings::default();
    let response = *input::get(&settings, &parts, bytes.as_bytes(), "char_9", None).unwrap_err();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let payload = to_bytes(response.into_body(), 4096).await.unwrap();
    let body: JsonValue = serde_json::from_slice(&payload).unwrap();
    assert_eq!(
        body.pointer("/error/type").unwrap(),
        "invalid_request_error"
    );
    assert_eq!(body.pointer("/error/param").unwrap(), "request_body");
    assert_eq!(body.pointer("/error/code").unwrap(), "400");
}

#[tokio::test]
async fn reject_tls_override() {
    let (parts, _) = request(Method::POST, CREATE).into_parts();
    let bytes = form(&[("name", "hero"), ("ssl_verify", "false")], true);
    let response = *input::create(&parts, &bytes).unwrap_err();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let payload = to_bytes(response.into_body(), 4096).await.unwrap();
    assert!(
        String::from_utf8(payload.to_vec())
            .unwrap()
            .contains("ssl_verify")
    );
}

#[tokio::test]
async fn create_overrides() {
    let (app, server) = gateway("200 OK", HERO);
    let mut call = request(Method::POST, CREATE);
    *call.body_mut() = Body::from(form(
        &[
            ("name", ""),
            ("target_model_names", "m1"),
            ("api_key", "sk-client"),
        ],
        true,
    ));
    call.headers_mut()
        .insert("custom-llm-provider", "azure".parse().unwrap());
    let (_, body) = send(app, call, StatusCode::OK).await;
    let id = encode_character_id("char_abc", "azure", Some("dep1"));
    assert_eq!(body.get("id"), Some(&JsonValue::from(id)));
    let wire = finish(server).await.unwrap();
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-client")
    );
    assert!(wire.body.contains("name=\"name\"\r\n\r\n\r\n"));
}

#[rstest]
#[case::create(
    Method::POST,
    CREATE,
    "POST /openai/v1/videos/characters",
    "azure/sora-2"
)]
#[case::lookup(
    Method::GET,
    GET,
    "GET /openai/v1/videos/characters/char_9",
    "azure/sora-2"
)]
#[case::configured(
    Method::GET,
    GET,
    "GET /openai/v1/videos/characters/char_9",
    "sora-2, custom_llm_provider: azure"
)]
#[tokio::test]
async fn azure_character(
    #[case] method: Method,
    #[case] path: &str,
    #[case] expected: &str,
    #[case] model: &str,
) {
    let (app, server) = deployment_gateway("200 OK", HERO, model, "");
    let (_, body) = send(app, request(method, path), StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(HERO).unwrap());
    let wire = finish(server).await.unwrap();
    assert_eq!(wire.line, format!("{expected} HTTP/1.1"));
    let headers = wire.head.to_ascii_lowercase();
    assert!(headers.contains("api-key: sk-upstream"));
}

#[tokio::test]
async fn hosted_lookup() {
    let (app, server) = deployment_gateway("200 OK", HERO, "hosted_vllm/sora-2", "");
    let (_, body) = send(app, request(Method::GET, GET), StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(HERO).unwrap());
    let wire = finish(server).await.unwrap();
    assert_eq!(wire.line, "GET /v1/videos/characters/char_9 HTTP/1.1");
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-upstream")
    );
}

#[test]
fn invalid_arguments() {
    let VideoRouterError::Mapped { class, message } = sdk::invalid("invalid timeout") else {
        panic!("expected an invalid argument error");
    };
    assert_eq!(class.metadata().status_code, 400);
    assert_eq!(message, "invalid timeout");
}

#[rstest]
#[case::deployment(
    Method::GET,
    GET,
    "azure_ad_token: stored",
    "stored",
    "stable/characters/char_9"
)]
#[case::request(
    Method::POST,
    CREATE,
    "azure_ad_token: stored",
    "caller",
    "override/characters"
)]
#[case::environment(
    Method::GET,
    GET,
    "api_key: null",
    "ambient",
    "stable/characters/char_9"
)]
#[tokio::test]
async fn azure_credentials(
    #[case] method: Method,
    #[case] path: &str,
    #[case] credential: &str,
    #[case] token: &str,
    #[case] suffix: &str,
) {
    let model = "azure/sora-2, api_version: stable";
    let (app, server) = configured_gateway("200 OK", HERO, model, "", credential);
    let mut call = request(method.clone(), path);
    if method == Method::POST {
        *call.body_mut() = Body::from(form(
            &[
                ("name", "hero"),
                ("api_version", "override"),
                ("azure_ad_token", "caller"),
            ],
            true,
        ));
    }
    let (_, body) = send(app, call, StatusCode::OK).await;
    assert_eq!(body, serde_json::from_str::<JsonValue>(HERO).unwrap());
    let sent = finish(server).await.unwrap();
    assert_eq!(
        sent.line,
        format!("{method} /openai/v1/videos?api-version={suffix} HTTP/1.1")
    );
    assert!(
        sent.head
            .to_ascii_lowercase()
            .contains(&format!("authorization: bearer {token}"))
    );
}
