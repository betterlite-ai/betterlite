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
use rstest::rstest;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::routes;
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::eval_call_route::{EvalCallRoute, EvalDeployments};
use crate::api::responses_routes::processing::Admission;
use crate::api::vector_file_routes::tests::support::{
    context, proxy_failure, rate_limited_failure,
};
use crate::guardrails::callback_caps::errors::HttpException;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::key::PreCallKey as _;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput, PreCallSettings, PreCallStep};
use crate::proxy_logging::state::callbacks::install_hooks_service;
use crate::proxy_logging::testing::RecordingProxyHooks;
use crate::routes::tests::{empty_config, state_for};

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
        let step = PreCallStep::<MessagesKey>::standalone(PreCallSettings::default());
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
    let bytes = to_bytes(response.into_body(), 65_536).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[rstest]
#[case::post(Method::POST, COLLECTION, StatusCode::FORBIDDEN)]
#[case::list(Method::GET, COLLECTION, StatusCode::FORBIDDEN)]
#[case::get(Method::GET, ITEM, StatusCode::FORBIDDEN)]
#[case::update(Method::POST, ITEM, StatusCode::METHOD_NOT_ALLOWED)]
#[case::delete(Method::DELETE, COLLECTION, StatusCode::METHOD_NOT_ALLOWED)]
#[case::head(Method::HEAD, ITEM, StatusCode::METHOD_NOT_ALLOWED)]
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

#[tokio::test]
async fn missing_identity_stops_early() {
    let app = Fixture::refusing();
    let unsigned = Request::post(COLLECTION).body(Body::from("{")).unwrap();
    let body = read(app.send(unsigned, StatusCode::UNAUTHORIZED).await).await;
    assert_eq!(body["error"]["type"], "auth_error");
    assert!(app.probe.seen.lock().unwrap().is_empty());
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

#[tokio::test]
async fn invalid_query_precedes_body() {
    let app = Fixture::refusing();
    let incoming = request(Method::GET, "/v1/evals?limit=x", r#"{"limit":1}"#);
    let response = app.send(incoming, StatusCode::UNPROCESSABLE_ENTITY).await;
    let body = read(response).await;
    assert_eq!(body["detail"][0]["type"], "int_parsing");
    assert_eq!(body["detail"][0]["loc"][1], "limit");
    assert!(app.probe.seen.lock().unwrap().is_empty());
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
#[tokio::test]
async fn response_contracts(
    #[case] method: Method,
    #[case] uri: &str,
    #[case] payload: &str,
    #[case] result: &str,
    #[case] line: &str,
) {
    let (app, server) = provider("200 OK", result);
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
    let body = read(response).await;
    let expected = if result == PAGE {
        serde_json::to_value(serde_json::from_str::<ListEvalsResponse>(PAGE).unwrap()).unwrap()
    } else {
        serde_json::to_value(serde_json::from_str::<Eval>(RESULT).unwrap()).unwrap()
    };
    assert_eq!(body, expected);
    assert_eq!(finish(server).await.line, line);
    let recorded = app.hooks.calls();
    assert_eq!(recorded.successes, 1);
    assert_eq!(recorded.headers, 1);
    assert_eq!(recorded.failures, 0);
    assert_eq!(recorded.during.len(), 1);
    assert_eq!(recorded.during.first().unwrap().name(), app.take().route);
}

fn assert_failure(body: &JsonValue, status: StatusCode, kind: &str) {
    assert_eq!(body["error"]["type"], kind);
    assert_eq!(body["error"]["param"], JsonValue::Null);
    assert_eq!(body["error"]["code"], status.as_str());
}

#[rstest]
#[case::create(Method::POST, COLLECTION)]
#[case::list(Method::GET, COLLECTION)]
#[case::get(Method::GET, ITEM)]
#[tokio::test]
async fn error_handling(#[case] method: Method, #[case] uri: &str) {
    let app = Fixture::refusing();
    app.hooks.set_failure(Some(HttpException {
        status: 429,
        detail: "retry later".to_owned(),
    }));
    app.hooks.set_headers(BTreeMap::from([
        ("retry-after".to_owned(), "8".to_owned()),
        ("Set-Cookie".to_owned(), "drop".to_owned()),
    ]));
    let response = app
        .send(request(method, uri, ""), StatusCode::TOO_MANY_REQUESTS)
        .await;
    assert_eq!(response.headers()["retry-after"], "8");
    assert!(!response.headers().contains_key("set-cookie"));
    let body = read(response).await;
    assert_failure(&body, StatusCode::TOO_MANY_REQUESTS, "rate_limit_error");
    assert_eq!(body["error"]["message"], "retry later");
    let calls = app.hooks.calls();
    assert_eq!(calls.failures, 1);
    assert_eq!(calls.headers, 1);
    assert_eq!(calls.successes, 0);
    assert!(calls.during.is_empty());
}

#[tokio::test]
async fn proxy_failure_keeps_fields() {
    let mut failure = proxy_failure("over budget", "budget_error", 402);
    failure.param = Some("account".to_owned());
    failure
        .headers
        .insert("x-budget".to_owned(), "none".to_owned());
    failure
        .headers
        .insert("cookie".to_owned(), "private".to_owned());
    let app = Fixture::build(Some(PreCallFailure::Proxy(failure)), None);
    let response = app
        .send(request(Method::GET, ITEM, ""), StatusCode::PAYMENT_REQUIRED)
        .await;
    assert_eq!(response.headers()["x-budget"], "none");
    assert!(!response.headers().contains_key("cookie"));
    let body = read(response).await;
    assert_eq!(body["error"]["type"], "budget_error");
    assert_eq!(body["error"]["code"], "402");
    assert_eq!(body["error"]["param"], "account");
}

#[tokio::test]
async fn rate_limit_retains_detail() {
    let app = Fixture::build(
        Some(PreCallFailure::RateLimited(rate_limited_failure(
            "try later",
        ))),
        None,
    );
    let response = app
        .send(
            request(Method::GET, ITEM, ""),
            StatusCode::TOO_MANY_REQUESTS,
        )
        .await;
    let body = read(response).await;
    assert_failure(&body, StatusCode::TOO_MANY_REQUESTS, "rate_limit_error");
    assert_eq!(body["error"]["message"], "try later");
}

#[tokio::test]
async fn failed_lookup_uses_handler() {
    let app = Fixture::build(None, None);
    let response = app
        .send(request(Method::GET, ITEM, ""), StatusCode::BAD_REQUEST)
        .await;
    assert_eq!(response.headers()["x-litellm-call-id"], "eval-call");
    let body = read(response).await;
    assert_failure(&body, StatusCode::BAD_REQUEST, "invalid_request_error");
    let message = body["error"]["message"].as_str().unwrap();
    assert!(message.contains("/evals/{eval_id}"));
    assert!(message.contains("resolved"));
    assert_eq!(body["error"]["provider_specific_fields"]["error"], message);
    assert_eq!(app.hooks.calls().failures, 1);
}

#[tokio::test]
async fn sdk_error_calls_failure_hook() {
    let (app, server) = provider("404 Not Found", r#"{"error":{"message":"missing"}}"#);
    let response = app
        .send(
            request(Method::POST, COLLECTION, CREATE),
            StatusCode::NOT_FOUND,
        )
        .await;
    assert_eq!(response.headers()["x-litellm-call-id"], "eval-call");
    assert_eq!(
        response.headers()["llm_provider-x-request-id"],
        "ev-upstream"
    );
    assert!(!response.headers().contains_key("llm_provider-set-cookie"));
    assert_failure(
        &read(response).await,
        StatusCode::NOT_FOUND,
        "invalid_request_error",
    );
    assert_eq!(finish(server).await.line, "POST /account/v1/evals HTTP/1.1");
    assert_eq!(app.hooks.calls().failures, 1);
}

#[rstest]
#[case::base(r#"{"api_base":"http://untrusted.invalid"}"#)]
#[case::host(r#"{"extra_headers":{"Host":"untrusted.invalid"}}"#)]
#[tokio::test]
async fn destination_is_server_owned(#[case] payload: &str) {
    let app = Fixture::refusing();
    app.send(
        request(Method::GET, COLLECTION, payload),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert!(app.probe.seen.lock().unwrap().is_empty());
}

#[rstest]
#[case::missing(Method::POST, COLLECTION, "", "data_source_config")]
#[case::malformed(
    Method::POST,
    COLLECTION,
    r#"{"data_source_config":{},"testing_criteria":[]}"#,
    "data_source_config"
)]
#[case::limit(Method::GET, COLLECTION, r#"{"limit":"ten"}"#, "limit")]
#[case::timeout(Method::GET, ITEM, r#"{"timeout":-1}"#, "timeout")]
#[case::provider(
    Method::GET,
    ITEM,
    r#"{"custom_llm_provider":1}"#,
    "custom_llm_provider"
)]
#[tokio::test]
async fn invalid_arguments(
    #[case] method: Method,
    #[case] uri: &str,
    #[case] payload: &str,
    #[case] field: &str,
) {
    let app = Fixture::build(None, Some("http://127.0.0.1:1".to_owned()));
    let response = app
        .send(request(method, uri, payload), StatusCode::BAD_REQUEST)
        .await;
    let body = read(response).await;
    assert_eq!(body["error"]["type"], "invalid_request_error");
    assert_eq!(body["error"]["param"], field);
    assert_eq!(app.hooks.calls().failures, 1);
}
