#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::evals::types::{Eval, ListEvalsResponse};
use betterlite_openai::openai_base_config::Object;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::routes;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::eval_call_route::{EvalCallRoute, EvalDeployments};
use crate::api::vector_file_routes::tests::support::context;
use crate::app::inference::route_pre_call::tests::standalone::Admission;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::key::PreCallKey as _;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};
use crate::pre_call_step::{PreCallSettings, PreCallStep};
use crate::proxy_logging::state::ProxyLogging;
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::tests::{empty_config, state_for};

mod error_handling;

const MAX_RESPONSE_BYTES: usize = 0x0001_0000;
const COLLECTION: &str = "/v1/evals";
const ITEM: &str = "/v1/evals/ev-1";
const CREATE: &str =
    r#"{"name":"checks","data_source_config":{"type":"logs"},"testing_criteria":[]}"#;
const RESULT: &str = r#"{"id":"ev-1","created_at":17,"data_source_config":{},"testing_criteria":[],"ignored":"secret"}"#;
const PAGE: &str = r#"{"data":[{"id":"ev-2","created_at":18,"data_source_config":{},"testing_criteria":[]}],"first_id":"ev-2","has_more":true}"#;

struct Seen {
    route: &'static str,
    model: Option<String>,
    data: Object,
    uri: String,
}

struct Probe {
    seen: Mutex<Vec<Seen>>,
    failure: Option<PreCallFailure>,
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Probe {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert!(!input.skip_guardrails);
        assert_eq!(input.version, Some(env!("CARGO_PKG_VERSION")));
        assert_eq!(
            MessagesKey::new(input.key).unwrap().team_id(),
            Some("research")
        );
        self.seen.lock().unwrap().push(Seen {
            route: <&str>::from(input.route_type),
            model: input.model.map(str::to_owned),
            data: input.data.clone(),
            uri: input.request.uri.to_string(),
        });
        if let Some(failure) = &self.failure {
            return Err(PreCallError {
                data: input.data,
                failure: failure.clone(),
            });
        }
        let redactor = Arc::new(Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap());
        let step = PreCallStep::<MessagesKey>::standalone(PreCallSettings::default(), redactor);
        let mut output = Admission(Arc::new(step)).pre_call(input).await?;
        // Only a lookup after admission can see this alias.
        output
            .data
            .insert("model".to_owned(), JsonValue::from("resolved"));
        Ok(output)
    }
}

struct Deployment(String);

impl EvalDeployments for Deployment {
    fn credentials_for_id(&self, model_id: &str) -> Option<Object> {
        assert_eq!(model_id, "resolved");
        Some(Object::from_iter([
            ("api_base".to_owned(), JsonValue::from(self.0.clone())),
            ("api_key".to_owned(), JsonValue::from("deployment-key")),
        ]))
    }

    fn group_params(&self, _model_group: &str) -> Option<Object> {
        panic!("the resolved deployment has credentials")
    }
}

struct Blocked;

impl BlockedModels for Blocked {
    fn all_blocked(&self, model: &str, team_id: Option<&str>) -> bool {
        assert_eq!(model, "resolved");
        assert_eq!(team_id, Some("research"));
        false
    }
}

struct Fixture {
    router: Router,
    probe: Arc<Probe>,
    hooks: Arc<RecordingProxyHooks>,
    logging: Arc<ProxyLogging>,
}

impl Fixture {
    fn build(failure: Option<PreCallFailure>, base: Option<String>) -> Self {
        let state = state_for(&empty_config());
        let hooks = Arc::new(RecordingProxyHooks::default());
        install_hooks_service(
            &state.shared.proxy_logging,
            Arc::<RecordingProxyHooks>::clone(&hooks),
        );
        let probe = Arc::new(Probe {
            seen: Mutex::new(Vec::new()),
            failure,
        });
        let deployments = base.map(|url| -> Arc<dyn EvalDeployments> { Arc::new(Deployment(url)) });
        let calls = EvalCallRoute::new(deployments, Arc::new(Blocked), None);
        let router = routes(&state, Arc::<Probe>::clone(&probe), Arc::new(calls));
        Self {
            router,
            probe,
            hooks,
            logging: Arc::clone(&state.shared.proxy_logging),
        }
    }

    fn refusing() -> Self {
        let failure = PreCallFailure::Http {
            status: 403,
            detail: JsonValue::from("guardrail"),
        };
        Self::build(Some(failure), None)
    }

    fn take(&self) -> Seen {
        let mut calls = self.probe.seen.lock().unwrap();
        assert_eq!(calls.len(), 1);
        calls.pop().unwrap()
    }

    async fn send(&self, request: Request<Body>, status: StatusCode) -> Response {
        let response = self.router.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status);
        response
    }
}

fn request(method: Method, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .extension(context(r#"{"team_id":"research"}"#))
        .header("x-litellm-call-id", "eval-call")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

async fn read(response: Response) -> JsonValue {
    let bytes = to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[rstest]
#[case::post(Method::POST, COLLECTION, StatusCode::FORBIDDEN)]
#[case::list(Method::GET, COLLECTION, StatusCode::FORBIDDEN)]
#[case::get(Method::GET, ITEM, StatusCode::FORBIDDEN)]
#[case::update(Method::POST, ITEM, StatusCode::METHOD_NOT_ALLOWED)]
#[case::delete(Method::DELETE, COLLECTION, StatusCode::METHOD_NOT_ALLOWED)]
#[case::head(Method::HEAD, ITEM, StatusCode::FORBIDDEN)]
#[case::head_list(Method::HEAD, COLLECTION, StatusCode::FORBIDDEN)]
#[case::unversioned(Method::GET, "/evals", StatusCode::NOT_FOUND)]
#[case::runs(Method::GET, "/v1/evals/ev-1/runs", StatusCode::NOT_FOUND)]
#[tokio::test]
async fn http_routes(#[case] method: Method, #[case] uri: &str, #[case] status: StatusCode) {
    let app = Fixture::refusing();
    app.send(request(method, uri, ""), status).await;
    assert_eq!(
        app.hooks.calls().failures,
        usize::from(status == StatusCode::FORBIDDEN)
    );
}

#[rstest]
#[case::create_body(
    Method::POST,
    "/v1/evals?model=query",
    r#"{"model":"body"}"#,
    "head",
    Some("body")
)]
#[case::create_query(Method::POST, "/v1/evals?model=q%2Fr", "{}", "head", Some("q/r"))]
#[case::create_header(Method::POST, COLLECTION, "", "header", Some("header"))]
#[case::list_body(
    Method::GET,
    "/v1/evals?model=q",
    r#"{"model":"body"}"#,
    "head",
    Some("body")
)]
#[case::list_query(
    Method::GET,
    "/v1/evals?model=q&model=last",
    r#"{"model":""}"#,
    "head",
    Some("last")
)]
#[case::list_header(
    Method::GET,
    "/v1/evals?model=",
    r#"{"model":null}"#,
    "head",
    Some("head")
)]
#[case::get_body(
    Method::GET,
    "/v1/evals/id?model=q",
    r#"{"model":"body"}"#,
    "head",
    Some("body")
)]
#[case::get_query(Method::GET, "/v1/evals/id?model=q", "", "head", Some("q"))]
#[case::get_header(Method::GET, ITEM, r#"{"model":""}"#, "head", Some("head"))]
#[case::none(Method::GET, ITEM, "", "", None)]
#[case::empty_body_model(Method::GET, ITEM, r#"{"model":""}"#, "", Some(""))]
#[tokio::test]
async fn model_selection(
    #[case] method: Method,
    #[case] uri: &str,
    #[case] body: &str,
    #[case] header: &str,
    #[case] expected: Option<&str>,
) {
    let app = Fixture::refusing();
    let mut incoming = request(method, uri, body);
    incoming
        .headers_mut()
        .insert("x-litellm-model", header.parse().unwrap());
    app.send(incoming, StatusCode::FORBIDDEN).await;
    let seen = app.take();
    assert_eq!(seen.model.as_deref(), expected);
    assert_eq!(
        seen.data.get("model").cloned(),
        expected.map(JsonValue::from)
    );
}

#[rstest]
#[case::defaults("", "", r#"{"limit":20}"#)]
#[case::query(
    "?limit=3&before=b&after=a&order=asc&order_by=updated_at&other=x",
    "",
    r#"{"limit":3,"before":"b","after":"a","order":"asc","order_by":"updated_at"}"#
)]
#[case::body(
    "?limit=3&after=a&before=b&order=asc&order_by=updated_at",
    r#"{"limit":0,"after":"","before":"other","order":"desc","order_by":"created_at"}"#,
    r#"{"limit":0,"after":"","before":"other","order":"desc","order_by":"created_at"}"#
)]
#[case::nulls(
    "?limit=3&after=a&before=b&order=asc&order_by=updated_at",
    r#"{"limit":null,"before":null,"after":null,"order":null,"order_by":null}"#,
    r#"{"limit":null,"before":null,"after":null,"order":null,"order_by":null}"#
)]
#[case::mixed(
    "?after=first&after=second&order_by=created_at&before=",
    r#"{"limit":9,"before":null}"#,
    r#"{"after":"second","order_by":"created_at","before":null,"limit":9}"#
)]
#[tokio::test]
async fn list_query_defaults(#[case] query: &str, #[case] body: &str, #[case] expected: &str) {
    let app = Fixture::refusing();
    let incoming = request(Method::GET, &format!("{COLLECTION}{query}"), body);
    app.send(incoming, StatusCode::FORBIDDEN).await;
    let mut data = app.take().data;
    assert_eq!(
        data.remove("custom_llm_provider"),
        Some(JsonValue::from("openai"))
    );
    assert_eq!(data, serde_json::from_str::<Object>(expected).unwrap());
}

#[rstest]
#[case::create(Method::POST, COLLECTION, "", Some("openai"))]
#[case::query(Method::GET, "/v1/evals?custom_llm_provider=azure", "", Some("azure"))]
#[case::get_body(
    Method::GET,
    "/v1/evals/e?custom_llm_provider=azure",
    r#"{"custom_llm_provider":"vertex_ai"}"#,
    Some("vertex_ai")
)]
#[case::empty(Method::POST, COLLECTION, r#"{"custom_llm_provider":""}"#, Some(""))]
#[case::create_null(
    Method::POST,
    "/v1/evals?custom_llm_provider=azure",
    r#"{"custom_llm_provider":null}"#,
    None
)]
#[case::list_null(Method::GET, COLLECTION, r#"{"custom_llm_provider":null}"#, None)]
#[case::get_null(Method::GET, ITEM, r#"{"custom_llm_provider":null}"#, None)]
#[tokio::test]
async fn provider_null_handling(
    #[case] method: Method,
    #[case] uri: &str,
    #[case] body: &str,
    #[case] expected: Option<&str>,
) {
    let app = Fixture::refusing();
    app.send(request(method, uri, body), StatusCode::FORBIDDEN)
        .await;
    let provider = app.take().data.remove("custom_llm_provider").unwrap();
    assert_eq!(provider, expected.map_or(JsonValue::Null, JsonValue::from));
}

#[rstest]
#[case::create(Method::POST, COLLECTION, "{")]
#[case::list(Method::GET, COLLECTION, "{} trailing")]
#[case::get(Method::GET, ITEM, " ")]
#[case::array(Method::GET, ITEM, "[]")]
#[tokio::test]
async fn malformed_body(#[case] method: Method, #[case] uri: &str, #[case] raw: &str) {
    let app = Fixture::refusing();
    let response = app
        .send(request(method, uri, raw), StatusCode::BAD_REQUEST)
        .await;
    let body = read(response).await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["code"], "400");
    assert_eq!(body["error"]["param"], JsonValue::Null);
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("line 1")
    );
    assert!(app.probe.seen.lock().unwrap().is_empty());
    assert_eq!(app.hooks.calls().failures, 0);
}

#[rstest]
#[case::create(Method::POST, "/v1/evals?limit=bad", "acreate_eval")]
#[case::list(Method::GET, COLLECTION, "alist_evals")]
#[case::get(Method::GET, "/v1/evals/a?limit=bad", "aget_eval")]
#[tokio::test]
async fn processor_delegation(#[case] method: Method, #[case] uri: &str, #[case] route: &str) {
    let app = Fixture::refusing();
    let body = r#"{"model":"account","custom_field":7}"#;
    let response = app
        .send(request(method, uri, body), StatusCode::FORBIDDEN)
        .await;
    let seen = app.take();
    assert_eq!(seen.route, route);
    assert_eq!(seen.uri, uri);
    assert_eq!(seen.model.as_deref(), Some("account"));
    assert_eq!(seen.data.get("custom_field"), Some(&JsonValue::from(7_i64)));
    assert_eq!(seen.data.contains_key("limit"), route == "alist_evals");
    assert_eq!(read(response).await["error"]["type"], "permission_error");
    assert_eq!(app.hooks.calls().failures, 1);
}

fn provider(status: &str, result: &str) -> (Fixture, Serving) {
    let reply_bytes = reply(
        status,
        &[
            ("content-type", "application/json"),
            ("x-request-id", "ev-upstream"),
            ("set-cookie", "private"),
            ("retry-after", "7"),
        ],
        result,
    );
    let server = serve(reply_bytes, Duration::ZERO).unwrap();
    let app = Fixture::build(None, Some(format!("http://{}/account", server.address)));
    (app, server)
}

async fn finish(server: Serving) -> Captured {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    let captured = tasks.join_next().await.unwrap().unwrap().unwrap();
    assert!(
        captured
            .head
            .to_ascii_lowercase()
            .contains("authorization: bearer deployment-key")
    );
    captured
}

#[rstest]
#[case::ordinary("", None)]
#[case::nested(
    r#","extra_body":{"metadata":{"value":"explicit"},"flag":true}"#,
    Some("explicit")
)]
#[case::null_extras(r#","extra_body":null,"extra_query":null"#, None)]
#[tokio::test]
async fn create_metadata(#[case] extra: &str, #[case] expected: Option<&str>) {
    let (app, server) = provider("200 OK", RESULT);
    let payload = format!(
        r#"{{"metadata":{{"value":"internal"}},"name":"original","data_source_config":{{"type":"logs"}},"testing_criteria":[{{"type":"ground_truth"}}]{extra}}}"#
    );
    app.send(request(Method::POST, COLLECTION, &payload), StatusCode::OK)
        .await;
    assert_eq!(app.take().data["metadata"]["value"], "internal");
    let captured = finish(server).await;
    let sent: JsonValue = serde_json::from_str(&captured.body).unwrap();
    assert_eq!(sent["name"], "original");
    assert_eq!(sent["data_source_config"]["type"], "logs");
    assert_eq!(sent["testing_criteria"][0]["type"], "ground_truth");
    assert_eq!(sent.get("metadata").is_some(), expected.is_some());
    assert_eq!(
        sent.pointer("/metadata/value").and_then(JsonValue::as_str),
        expected
    );
    assert_eq!(
        sent.get("flag").and_then(JsonValue::as_bool),
        expected.map(|_| true)
    );
    assert!(!captured.body.contains("internal"));
}

#[tokio::test]
async fn path_id_override() {
    let (app, server) = provider("200 OK", RESULT);
    let incoming = request(
        Method::GET,
        "/v1/evals/from%20path?eval_id=query",
        r#"{"eval_id":"body"}"#,
    );
    app.send(incoming, StatusCode::OK).await;
    assert_eq!(app.take().data["eval_id"], "from path");
    assert_eq!(
        finish(server).await.line,
        "GET /account/v1/evals/from%20path HTTP/1.1"
    );
}

#[rstest]
#[case::create(
    Method::POST,
    COLLECTION,
    CREATE,
    RESULT,
    "POST /account/v1/evals HTTP/1.1"
)]
#[case::get(Method::GET, ITEM, "", RESULT, "GET /account/v1/evals/ev-1 HTTP/1.1")]
#[case::list(
    Method::GET,
    COLLECTION,
    "",
    PAGE,
    "GET /account/v1/evals?limit=20 HTTP/1.1"
)]
#[case::list_body(
    Method::GET,
    "/v1/evals?limit=2&before=b",
    r#"{"limit":null,"order":"asc","before":null}"#,
    PAGE,
    "GET /account/v1/evals?order=asc HTTP/1.1"
)]
#[case::overlay(
    Method::GET,
    "/v1/evals?limit=2",
    r#"{"limit":4,"extra_query":{"limit":5},"custom_llm_provider":null}"#,
    PAGE,
    "GET /account/v1/evals?limit=5 HTTP/1.1"
)]
#[case::null_query(
    Method::GET,
    COLLECTION,
    r#"{"extra_query":null}"#,
    PAGE,
    "GET /account/v1/evals?limit=20 HTTP/1.1"
)]
#[case::get_null_query(
    Method::GET,
    ITEM,
    r#"{"extra_query":null}"#,
    RESULT,
    "GET /account/v1/evals/ev-1 HTTP/1.1"
)]
#[case::head_item(Method::HEAD, ITEM, "", RESULT, "GET /account/v1/evals/ev-1 HTTP/1.1")]
#[case::head_list(
    Method::HEAD,
    COLLECTION,
    "",
    PAGE,
    "GET /account/v1/evals?limit=20 HTTP/1.1"
)]
#[tokio::test]
async fn response_contracts(
    #[case] method: Method,
    #[case] uri: &str,
    #[case] payload: &str,
    #[case] result: &str,
    #[case] line: &str,
) {
    let (app, server) = provider("200 OK", result);
    let head = method == Method::HEAD;
    app.hooks.set_headers(BTreeMap::from([(
        "x-eval-hook".to_owned(),
        "ok".to_owned(),
    )]));
    let response = app
        .send(request(method, uri, payload), StatusCode::OK)
        .await;
    let headers = response.headers();
    assert_eq!(headers["x-litellm-call-id"], "eval-call");
    assert_eq!(headers["x-litellm-version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(headers["x-eval-hook"], "ok");
    assert!(!headers.contains_key("x-litellm-response-cost"));
    let seen = app.take();
    if head {
        let route = if uri == COLLECTION {
            "alist_evals"
        } else {
            "aget_eval"
        };
        assert_eq!(seen.route, route);
        let bytes = to_bytes(response.into_body(), MAX_RESPONSE_BYTES)
            .await
            .unwrap();
        assert!(bytes.is_empty());
    } else {
        assert_eq!(read(response).await, expected_body(result));
    }
    assert_eq!(finish(server).await.line, line);
    let recorded = app.hooks.calls();
    assert_eq!(recorded.successes, 1);
    assert_eq!(recorded.headers, 1);
    assert_eq!(recorded.failures, 0);
    assert_eq!(recorded.during.len(), 1);
    assert_eq!(recorded.during.first().unwrap().name(), seen.route);
}

fn expected_body(result: &str) -> JsonValue {
    if result == PAGE {
        serde_json::to_value(serde_json::from_str::<ListEvalsResponse>(PAGE).unwrap()).unwrap()
    } else {
        serde_json::to_value(serde_json::from_str::<Eval>(RESULT).unwrap()).unwrap()
    }
}
