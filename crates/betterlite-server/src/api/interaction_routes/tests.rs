#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth, readers::team_id};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rstest::rstest;
use tower::ServiceExt as _;

use super::processing::{InteractionCall, InteractionProcessing};
use super::routes;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::llm_api_exception::LlmApiFailure;
use crate::app::inference::route_pre_call::tests::standalone::Admission;
use crate::auth::auth_context_sources::rewrite::Markers;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::routes::tests::state_for;

const CREATE: &str = r#"{"model":"gemini-2.5-flash","input":"hello","previous_interaction_id":"last","store":false,"generation_config":{"temperature":0}}"#;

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
        Admission(Arc::new(step)).pre_call(input).await
    }
}

// what the port was handed: the call the route built, and the data a failure was mapped over
#[derive(Default)]
struct Port {
    processed: Mutex<Vec<(&'static str, Option<String>, Object)>>,
    failed: Mutex<Vec<Object>>,
}

#[async_trait]
impl InteractionProcessing for Port {
    async fn process(&self, call: InteractionCall<'_>) -> Result<Response, LlmApiFailure> {
        assert_eq!(call.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(team_id(call.key), Some("lab"));
        let route = <&str>::from(call.operation.route());
        let model = call.client_model.map(str::to_owned);
        self.processed
            .lock()
            .unwrap()
            .push((route, model, call.data.clone()));
        Ok((StatusCode::OK, "processed").into_response())
    }

    async fn handle_exception(
        &self,
        _failure: LlmApiFailure,
        data: &Object,
        _key: &UserAPIKeyAuth,
    ) -> Response {
        self.failed.lock().unwrap().push(data.clone());
        (StatusCode::FORBIDDEN, "handled").into_response()
    }
}

struct App {
    router: Router,
    probe: Arc<Probe>,
    port: Arc<Port>,
}

impl App {
    fn new() -> Self {
        let config = ConfigLoader {
            lookup: BTreeMap::new(),
        }
        .load("")
        .unwrap();
        let server = state_for(&config);
        let probe = Arc::new(Probe::default());
        let port = Arc::new(Port::default());
        let router = routes(
            &server,
            Arc::<Probe>::clone(&probe),
            Arc::<Port>::clone(&port),
        );
        Self {
            router,
            probe,
            port,
        }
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
        .body(Body::from(body))
        .unwrap()
}

async fn text(response: Response, status: StatusCode) -> String {
    assert_eq!(response.status(), status);
    let bytes = to_bytes(response.into_body(), 0x0001_0000).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

#[rstest]
#[case::short("/interactions")]
#[case::beta("/v1beta/interactions")]
#[tokio::test]
async fn create_forwards_body(#[case] path: &str) {
    let app = App::new();
    let response = app.send(Method::POST, path, CREATE).await;
    assert_eq!(text(response, StatusCode::OK).await, "processed");
    let seen = app.only_call();
    assert_eq!(seen.path, path);
    assert_eq!(seen.route, "acreate_interaction");
    assert_eq!(seen.model.as_deref(), Some("gemini-2.5-flash"));
    let mut expected: Object = serde_json::from_str(CREATE).unwrap();
    expected.insert("custom_llm_provider".to_owned(), JsonValue::from("gemini"));
    assert_eq!(seen.data, expected);
    let processed = app.port.processed.lock().unwrap();
    assert_eq!(processed.len(), 1);
    assert_eq!(processed[0].0, "acreate_interaction");
    assert_eq!(processed[0].2["input"], "hello");
}

#[tokio::test]
async fn the_alias_a_client_sent_is_the_model_the_answer_names() {
    let app = App::new();
    let mut call = request(Method::POST, "/interactions", CREATE);
    let markers = Markers {
        normalized: false,
        resolved: false,
        client_model: Some("alias".to_owned()),
    };
    call.extensions_mut().insert(markers);
    let response = app.router.clone().oneshot(call).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let processed = app.port.processed.lock().unwrap();
    assert_eq!(processed[0].1.as_deref(), Some("alias"));
}

#[rstest]
#[case::get(Method::GET, "/interactions/job%2D1", "aget_interaction")]
#[case::beta_get(Method::GET, "/v1beta/interactions/job-1", "aget_interaction")]
#[case::delete(Method::DELETE, "/interactions/job-1", "adelete_interaction")]
#[case::beta_delete(Method::DELETE, "/v1beta/interactions/job-1", "adelete_interaction")]
#[case::cancel(Method::POST, "/interactions/job-1/cancel", "acancel_interaction")]
#[case::beta_cancel(
    Method::POST,
    "/v1beta/interactions/job-1/cancel",
    "acancel_interaction"
)]
#[tokio::test]
async fn item_uses_only_path(#[case] method: Method, #[case] path: &str, #[case] route: &str) {
    let app = App::new();
    let uri = format!("{path}?custom_llm_provider=vertex_ai");
    let response = app.send(method, &uri, "invalid JSON").await;
    assert_eq!(response.status(), StatusCode::OK);
    let seen = app.only_call();
    assert_eq!(seen.path, path);
    assert_eq!(seen.route, route);
    assert_eq!(seen.model, None);
    assert_eq!(seen.data.len(), 2);
    assert_eq!(seen.data["interaction_id"], "job-1");
    assert_eq!(seen.data["custom_llm_provider"], "gemini");
}

#[rstest]
#[case::vertex(r#"{"custom_llm_provider":"vertex_ai"}"#, "vertex_ai")]
#[case::empty(r#"{"custom_llm_provider":""}"#, "")]
#[case::null(r#"{"custom_llm_provider":null}"#, "gemini")]
#[tokio::test]
async fn provider_before_denial(#[case] body: &'static str, #[case] provider: &str) {
    let app = App::new();
    let mut call = request(Method::POST, "/interactions", body);
    call.headers_mut().insert("deny", "yes".parse().unwrap());
    let response = app.router.clone().oneshot(call).await.unwrap();
    assert_eq!(text(response, StatusCode::FORBIDDEN).await, "handled");
    assert_eq!(app.only_call().data["custom_llm_provider"], provider);
    assert!(app.port.processed.lock().unwrap().is_empty());
    let failed = app.port.failed.lock().unwrap();
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0]["custom_llm_provider"], provider);
}

#[rstest]
#[case::no_key(Method::POST, "/interactions")]
#[case::get(Method::GET, "/v1beta/interactions/id")]
#[case::delete(Method::DELETE, "/interactions/id")]
#[case::cancel(Method::POST, "/v1beta/interactions/id/cancel")]
#[tokio::test]
async fn key_required(#[case] method: Method, #[case] path: &str) {
    let app = App::new();
    let mut call = request(method, path, "");
    call.extensions_mut().remove::<UserAPIKeyAuth>();
    let response = app.router.clone().oneshot(call).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert!(app.probe.0.lock().unwrap().is_empty());
    assert!(app.port.processed.lock().unwrap().is_empty());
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
    let app = App::new();
    let response = app.send(Method::POST, "/interactions", body).await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(app.probe.0.lock().unwrap().is_empty());
    assert!(app.port.processed.lock().unwrap().is_empty());
}
