#![cfg(test)]

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use axum::routing::{get, post};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth, readers::team_id};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_interactions::reservation::{ReleaseFuture, ReservationRelease};
use betterlite_models::call_helpers::metadata::MetadataMap;
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rstest::rstest;
use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::{VERSION, routes};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::vector_file_routes::tests::support::context;
use crate::app::inference::route_pre_call::tests::standalone::Admission;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::routes::tests::state_for;

const CREATE: &str = r#"{"model":"gemini-2.5-flash","input":"hello","previous_interaction_id":"last","store":false,"generation_config":{"temperature":0}}"#;
const RESULT: &str =
    r#"{"id":"job-1","model":"provider","status":"completed","steps":[{"text":"answer"}]}"#;
const STREAM: &str = r#"{"model":"gemini-2.5-flash","input":"hello","stream":true}"#;

#[derive(Clone, Default)]
struct Release(Arc<Mutex<Vec<MetadataMap>>>);

impl ReservationRelease for Release {
    type Error = Infallible;

    fn release<'call>(
        &'call self,
        reservation: &'call MetadataMap,
    ) -> ReleaseFuture<'call, Self::Error> {
        Box::pin(async move {
            self.0.lock().unwrap().push(reservation.clone());
            Ok(())
        })
    }
}

struct Seen {
    path: String,
    route: &'static str,
    model: Option<String>,
    data: Object,
}

#[derive(Default)]
struct Probe(Mutex<Vec<Seen>>);

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Probe {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert_eq!(team_id(input.key), Some("lab"));
        assert!(!input.skip_guardrails);
        assert_eq!(input.version, Some(env!("CARGO_PKG_VERSION")));
        self.0.lock().unwrap().push(Seen {
            path: input.request.uri.path().to_owned(),
            route: <&str>::from(input.route_type),
            model: input.model.map(str::to_owned),
            data: input.data.clone(),
        });
        if input.request.headers.contains_key("deny") {
            return Err(PreCallError {
                data: input.data,
                failure: PreCallFailure::Http {
                    status: 403,
                    detail: JsonValue::from("denied"),
                },
            });
        }
        let redactor = Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap());
        let step = PreCallStep::<MessagesKey>::standalone(PreCallSettings::default(), redactor);
        let mut prepared = Admission(Arc::new(step)).pre_call(input).await?;
        let data = &mut prepared.data;
        let metadata = if data.contains_key("background") {
            r#"{"user_api_key_budget_reservation":{"id":"held"}}"#
        } else if data.contains_key("extra_body") {
            r#"{"model_info":{"id":"deployment-1"}}"#
        } else {
            return Ok(prepared);
        };
        data.insert(
            "litellm_metadata".to_owned(),
            serde_json::from_str(metadata).unwrap(),
        );
        Ok(prepared)
    }
}

struct App {
    router: Router,
    probe: Arc<Probe>,
    release: Release,
    tasks: TaskTracker,
}

impl App {
    fn new(base: String) -> Self {
        let lookup = BTreeMap::from([
            ("GEMINI_API_BASE".to_owned(), base),
            ("GEMINI_API_KEY".to_owned(), "studio-test".to_owned()),
        ]);
        let config = ConfigLoader { lookup }.load("").unwrap();
        let server = state_for(&config);
        let probe = Arc::new(Probe::default());
        let release = Release::default();
        let tasks = TaskTracker::new();
        let router = routes(
            &server,
            Arc::<Probe>::clone(&probe),
            tasks.clone(),
            release.clone(),
        )
        .unwrap();
        Self {
            router,
            probe,
            release,
            tasks,
        }
    }

    fn upstream(status: &str, body: &str) -> (Self, Serving) {
        let fields = [("content-type", "application/json"), ("x-reply", "seen")];
        let bytes = reply(status, &fields, body);
        let mock = serve(bytes, Duration::ZERO).unwrap();
        (Self::new(format!("http://{}", mock.address)), mock)
    }

    async fn send(&self, method: Method, path: &str, body: &'static str) -> Response {
        let call = request(method, path, body);
        self.router.clone().oneshot(call).await.unwrap()
    }

    fn only_call(&self) -> Seen {
        let mut seen = self.probe.0.lock().unwrap();
        assert_eq!(seen.len(), 1);
        seen.pop().unwrap()
    }
}

fn request(method: Method, path: &str, body: &'static str) -> Request<Body> {
    let fields = serde_json::from_str(r#"{"team_id":"lab"}"#).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap();
    Request::builder()
        .method(method)
        .uri(path)
        .extension(key)
        .header("content-type", "application/json")
        .header("x-litellm-call-id", "interaction-call")
        .body(Body::from(body))
        .unwrap()
}

async fn captured(mock: Serving, key: &str) -> Captured {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || mock.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains(&format!("x-goog-api-key: {key}")));
    sent
}

async fn json(response: Response, status: StatusCode) -> JsonValue {
    assert_eq!(response.status(), status);
    assert_eq!(response.headers()["content-type"], "application/json");
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn headers(response: &Response) {
    assert_eq!(response.headers()["x-litellm-call-id"], "interaction-call");
    assert_eq!(response.headers()["x-litellm-version"], VERSION);
}

#[rstest]
#[case::short("/interactions")]
#[case::beta("/v1beta/interactions")]
#[tokio::test]
async fn create_forwards_body(#[case] path: &str) {
    let (app, mock) = App::upstream("200 OK", RESULT);
    let response = app.send(Method::POST, path, CREATE).await;
    headers(&response);
    assert_eq!(response.headers()["llm_provider-x-reply"], "seen");
    let answer = json(response, StatusCode::OK).await;
    assert_eq!(answer["model"], "gemini-2.5-flash");
    assert_eq!(answer.pointer("/steps/0/text").unwrap(), "answer");
    assert!(answer.get("_hidden_params").is_none());
    let seen = app.only_call();
    assert_eq!(seen.path, path);
    assert_eq!(seen.route, "acreate_interaction");
    assert_eq!(seen.model.as_deref(), Some("gemini-2.5-flash"));
    let mut expected: Object = serde_json::from_str(CREATE).unwrap();
    expected.insert("custom_llm_provider".to_owned(), JsonValue::from("gemini"));
    assert_eq!(seen.data, expected);
    let sent = captured(mock, "studio-test").await;
    assert_eq!(sent.line, "POST /v1beta/interactions HTTP/1.1");
    let data: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(data.get("input").unwrap(), "hello");
    assert_eq!(data.get("previous_interaction_id").unwrap(), "last");
    assert_eq!(data.get("store"), Some(&JsonValue::Bool(false)));
    assert_eq!(data["generation_config"]["temperature"], 0_i64);
}

#[rstest]
#[case::alias(CREATE, "alias", "alias")]
#[case::raw(
    r#"{"model":"gemini-2.5-flash","input":"hello","metadata":{"_complexity_router_return_raw_model_name":true}}"#,
    "alias",
    "provider"
)]
#[case::router(CREATE, "team-model-router", "provider")]
#[case::underscore(CREATE, "team_model_router", "provider")]
#[case::empty(CREATE, "", "provider")]
#[case::raw_litellm(
    r#"{"model":"gemini-2.5-flash","input":"hello","litellm_metadata":{"_complexity_router_return_raw_model_name":true}}"#,
    "alias",
    "provider"
)]
#[tokio::test]
async fn create_response_model(
    #[case] body: &'static str,
    #[case] alias: &str,
    #[case] expected: &str,
) {
    let (app, mock) = App::upstream("200 OK", RESULT);
    let mut call = request(Method::POST, "/interactions", body);
    let markers = Markers {
        normalized: false,
        resolved: false,
        client_model: Some(alias.to_owned()),
    };
    call.extensions_mut().insert(markers);
    let response = app.router.oneshot(call).await.unwrap();
    assert_eq!(json(response, StatusCode::OK).await["model"], expected);
    let sent = captured(mock, "studio-test").await;
    let data: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert_eq!(data["model"], "gemini-2.5-flash");
}

const GET: (&str, &str) = (
    "aget_interaction",
    "GET /v1beta/interactions/job-1 HTTP/1.1",
);
const DELETE: (&str, &str) = (
    "adelete_interaction",
    "DELETE /v1beta/interactions/job-1 HTTP/1.1",
);
const CANCEL: (&str, &str) = (
    "acancel_interaction",
    "POST /v1beta/interactions/job-1:cancel HTTP/1.1",
);

#[rstest]
#[case::get(Method::GET, "/interactions/job%2D1", GET)]
#[case::beta_get(Method::GET, "/v1beta/interactions/job-1", GET)]
#[case::delete(Method::DELETE, "/interactions/job-1", DELETE)]
#[case::beta_delete(Method::DELETE, "/v1beta/interactions/job-1", DELETE)]
#[case::cancel(Method::POST, "/interactions/job-1/cancel", CANCEL)]
#[case::beta_cancel(Method::POST, "/v1beta/interactions/job-1/cancel", CANCEL)]
#[tokio::test]
async fn item_uses_only_path(
    #[case] method: Method,
    #[case] path: &str,
    #[case] target: (&str, &str),
) {
    let (route, upstream) = target;
    let (app, mock) = App::upstream("200 OK", RESULT);
    let uri = format!("{path}?custom_llm_provider=vertex_ai");
    let response = app.send(method, &uri, "invalid JSON").await;
    headers(&response);
    let answer = json(response, StatusCode::OK).await;
    assert_eq!(answer.get("id").unwrap(), "job-1");
    if route == "adelete_interaction" {
        assert_eq!(answer.get("success"), Some(&JsonValue::Bool(true)));
    } else {
        assert_eq!(answer.get("status").unwrap(), "completed");
    }
    let seen = app.only_call();
    assert_eq!(seen.path, path);
    assert_eq!(seen.route, route);
    assert_eq!(seen.model, None);
    assert_eq!(seen.data.len(), 2);
    assert_eq!(seen.data["interaction_id"], "job-1");
    assert_eq!(seen.data["custom_llm_provider"], "gemini");
    assert_eq!(captured(mock, "studio-test").await.line, upstream);
}

#[tokio::test]
async fn agent_and_caller_key() {
    let (app, mock) = App::upstream("200 OK", RESULT);
    let body = r#"{"agent":"research","input":"news","api_key":"caller-key","extra_body":{"custom":1},"extra_headers":{"x-test":"ok"}}"#;
    let mut call = request(Method::POST, "/interactions", body);
    call.extensions_mut().remove::<UserAPIKeyAuth>();
    call.extensions_mut()
        .insert(context(r#"{"team_id":"lab"}"#));
    let response = app.router.oneshot(call).await.unwrap();
    assert_eq!(response.headers()["x-litellm-model-id"], "deployment-1");
    assert_eq!(json(response, StatusCode::OK).await["model"], "provider");
    let sent = captured(mock, "caller-key").await;
    let data: JsonValue = serde_json::from_str(&sent.body).unwrap();
    assert!(sent.head.to_ascii_lowercase().contains("x-test: ok"));
    assert_eq!(data.get("agent").unwrap(), "research");
    assert_eq!(data.get("custom").unwrap(), 1_i64);
    assert!(!sent.body.contains("caller-key"));
}

#[rstest]
#[case::vertex(r#"{"custom_llm_provider":"vertex_ai"}"#, "vertex_ai")]
#[case::empty(r#"{"custom_llm_provider":""}"#, "")]
#[case::null(r#"{"custom_llm_provider":null}"#, "gemini")]
#[tokio::test]
async fn provider_before_denial(#[case] body: &'static str, #[case] provider: &str) {
    let app = App::new("http://127.0.0.1:1".to_owned());
    let mut call = request(Method::POST, "/interactions", body);
    call.headers_mut().insert("deny", "yes".parse().unwrap());
    let response = app.router.clone().oneshot(call).await.unwrap();
    let answer = json(response, StatusCode::FORBIDDEN).await;
    assert_eq!(answer.pointer("/error/code").unwrap(), "403");
    assert_eq!(app.only_call().data["custom_llm_provider"], provider);
}

#[rstest]
#[case::no_key(Method::POST, "/interactions")]
#[case::get(Method::GET, "/v1beta/interactions/id")]
#[case::delete(Method::DELETE, "/interactions/id")]
#[case::cancel(Method::POST, "/v1beta/interactions/id/cancel")]
#[tokio::test]
async fn key_required(#[case] method: Method, #[case] path: &str) {
    let app = App::new("http://127.0.0.1:1".to_owned());
    let mut call = request(method, path, "");
    call.extensions_mut().remove::<UserAPIKeyAuth>();
    let response = app.router.clone().oneshot(call).await.unwrap();
    let answer = json(response, StatusCode::UNAUTHORIZED).await;
    assert_eq!(answer.pointer("/error/type").unwrap(), "auth_error");
    assert!(app.probe.0.lock().unwrap().is_empty());
}

#[rstest]
#[case::array("[]")]
#[case::invalid("no")]
#[case::base(r#"{"api_base":"http://example.org"}"#)]
#[case::tls(r#"{"ssl_verify":false}"#)]
#[case::host(r#"{"extra_headers":{"hOst":"example.org"}}"#)]
#[case::credential(r#"{"vertex_credentials":"path"}"#)]
#[case::alias(r#"{"vertex_ai_credentials":"path"}"#)]
#[tokio::test]
async fn invalid_before_admission(#[case] body: &'static str) {
    let app = App::new("http://127.0.0.1:1".to_owned());
    let response = app.send(Method::POST, "/interactions", body).await;
    let answer = json(response, StatusCode::BAD_REQUEST).await;
    assert!(answer.pointer("/error/message").is_some());
    assert!(app.probe.0.lock().unwrap().is_empty());
}

#[rstest]
#[case::model(r#"{"model":false}"#, "model")]
#[case::bad_type(r#"{"stream":"yes"}"#, "stream")]
#[case::negative(r#"{"timeout":-1}"#, "timeout")]
#[case::bad_provider(r#"{"custom_llm_provider":false}"#, "custom_llm_provider")]
#[tokio::test]
async fn invalid_argument(#[case] body: &'static str, #[case] field: &str) {
    let app = App::new("http://127.0.0.1:1".to_owned());
    let response = app.send(Method::POST, "/interactions", body).await;
    let answer = json(response, StatusCode::BAD_REQUEST).await;
    assert_eq!(answer.pointer("/error/param").unwrap(), field);
}

#[rstest]
#[case::create(Method::POST, "/interactions", CREATE)]
#[case::stream(Method::POST, "/v1beta/interactions", STREAM)]
#[case::get(Method::GET, "/interactions/id", "")]
#[case::delete(Method::DELETE, "/interactions/id", "")]
#[case::cancel(Method::POST, "/interactions/id/cancel", "")]
#[tokio::test]
async fn quota_before_first_byte(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &'static str,
) {
    let (app, mock) = App::upstream("429 Too Many Requests", "429 Quota exceeded");
    let response = app.send(method, path, body).await;
    headers(&response);
    let answer = json(response, StatusCode::TOO_MANY_REQUESTS).await;
    assert_eq!(answer.pointer("/error/code").unwrap(), "429");
    assert_eq!(answer.pointer("/error/type").unwrap(), "throttling_error");
    assert_eq!(answer.pointer("/error/param"), Some(&JsonValue::Null));
    assert!(!answer.to_string().contains("Quota exceeded"));
    captured(mock, "studio-test").await;
}

#[tokio::test]
async fn rejects_non_native_provider() {
    let app = App::new("http://127.0.0.1:1".to_owned());
    let body = r#"{"model":"gpt-4o","input":"hello","custom_llm_provider":"openai"}"#;
    let response = app.send(Method::POST, "/interactions", body).await;
    let answer = json(response, StatusCode::BAD_REQUEST).await;
    assert_eq!(answer.pointer("/error/code").unwrap(), "400");
}

#[tokio::test]
async fn native_events() {
    let events = "data: {\"id\":\"one\"}\n\ndata: {\"event_type\":\"interaction.completed\",\"id\":\"two\"}\n\n";
    let (app, mock) = App::upstream("200 OK", events);
    let response = app.send(Method::POST, "/interactions", STREAM).await;
    headers(&response);
    assert_eq!(response.headers()["llm_provider-x-reply"], "seen");
    let mime = response.headers()["content-type"].to_str().unwrap();
    assert!(mime.starts_with("text/event-stream"));
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    let text = str::from_utf8(&bytes).unwrap();
    assert!(text.starts_with("data: "));
    assert!(text.find("one").unwrap() < text.find("two").unwrap());
    assert!(text.contains("interaction.completed"));
    assert!(!text.contains("_hidden_params"));
    assert!(!text.contains(":null"));
    assert!(text.ends_with("data: [DONE]\n\n"));
    assert_eq!(
        captured(mock, "studio-test").await.line,
        "POST /v1beta/interactions?alt=sse HTTP/1.1"
    );
    app.tasks.close();
    app.tasks.wait().await;
}

#[tokio::test]
async fn delete_settles_create() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = App::new(format!("http://{}", listener.local_addr().unwrap()));
    let upstream = Router::new()
        .route(
            "/v1beta/interactions",
            post(|| async { r#"{"id":"job","status":"queued"}"# }),
        )
        .route(
            "/v1beta/interactions/job",
            get(|| async { r#"{"id":"job","status":"cancelled"}"# })
                .delete(|| async { StatusCode::NO_CONTENT }),
        );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move {
        axum::serve(listener, upstream).await.unwrap();
    });
    let body = r#"{"agent":"research","input":"hello","background":true}"#;
    let created = app.send(Method::POST, "/v1beta/interactions", body).await;
    assert_eq!(created.status(), StatusCode::OK);
    assert!(app.release.0.lock().unwrap().is_empty());
    let deleted = app.send(Method::DELETE, "/interactions/job", "").await;
    assert_eq!(deleted.status(), StatusCode::OK);
    tasks.shutdown().await;
    let expected: MetadataMap = serde_json::from_str(r#"{"id":"held"}"#).unwrap();
    assert_eq!(*app.release.0.lock().unwrap(), vec![expected]);
}
