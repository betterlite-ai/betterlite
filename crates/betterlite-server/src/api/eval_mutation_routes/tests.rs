#![cfg(test)]

use std::io;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Method, Request, StatusCode};
use axum::response::{IntoResponse as _, Response};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::session_auth::with_team_id;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::dispatch::llm_passthrough::ports::BlockedModels;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request as Captured;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_openai::openai_base_config::Object;
use betterlite_server_base::auth_context::testing::master_caller;
use futures_util::stream;
use rstest::rstest;
use tokio::sync::OnceCell;
use tokio::task::JoinSet;
use tower::ServiceExt as _;

use super::{EvalExceptions, Failure, FailureCall, routes};
use crate::api::anthropic_messages_routes::key::MessagesKey;
use crate::api::eval_call_route::{EvalCallRoute, EvalDeployments, EvalRouteError};
use crate::api::responses_routes::processing::Admission;
use crate::pre_call::failure::{PreCallError, PreCallFailure};
use crate::pre_call::key::PreCallKey as _;
use crate::pre_call_step::{PreCall, PreCallInput, PreCallOutput, PreCallSettings, PreCallStep};
use crate::routes::tests::{empty_config, state_for};

const ITEM: &str = "/v1/evals/ev-123";
const CANCEL: &str = "/v1/evals/ev-123/cancel";
const UPDATED: &str = r#"{"id":"ev-123","created_at":45,"data_source_config":{},"testing_criteria":[],"name":"after","extra":true}"#;
const DELETED: &str = r#"{"eval_id":"ev-123","deleted":true,"extra":false}"#;
const CANCELLED: &str = r#"{"id":"ev-123","status":"cancelled","extra":"hidden"}"#;

#[derive(Debug, Clone)]
struct Observed {
    data: Object,
    model: Option<String>,
    route: &'static str,
}

#[derive(Default)]
struct Calls {
    admitted: OnceCell<Observed>,
    caught: OnceCell<Failure>,
}

#[async_trait]
impl PreCall<UserAPIKeyAuth> for Calls {
    async fn pre_call(
        &self,
        input: PreCallInput<'_, UserAPIKeyAuth>,
    ) -> Result<PreCallOutput, PreCallError> {
        assert_eq!(
            MessagesKey::new(input.key).unwrap().team_id(),
            Some("research")
        );
        assert_eq!(input.version, Some(env!("CARGO_PKG_VERSION")));
        assert!(!input.skip_guardrails);
        self.admitted
            .set(Observed {
                data: input.data.clone(),
                model: input.model.map(str::to_owned),
                route: <&str>::from(input.route_type),
            })
            .unwrap();
        if !input.request.headers.contains_key("x-continue") {
            let mut data = input.data;
            data.insert("stage".to_owned(), JsonValue::from("stopped"));
            return Err(PreCallError {
                failure: PreCallFailure::Http {
                    status: 409,
                    detail: JsonValue::from("denied"),
                },
                data,
            });
        }
        let step = PreCallStep::<MessagesKey>::standalone(PreCallSettings::default());
        let mut output = Admission(Arc::new(step)).pre_call(input).await?;
        output
            .data
            .insert("model".to_owned(), JsonValue::from("selected"));
        Ok(output)
    }
}

#[async_trait]
impl EvalExceptions for Calls {
    async fn handle_llm_api_exception(&self, failure: Failure, call: FailureCall<'_>) -> Response {
        assert_eq!(
            MessagesKey::new(call.key).unwrap().team_id(),
            Some("research")
        );
        assert_eq!(call.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(
            call.data.get("eval_id"),
            self.admitted.get().unwrap().data.get("eval_id")
        );
        assert!(call.request.uri.path().starts_with("/v1/evals/"));
        if matches!(failure, Failure::PreCall(_)) {
            assert_eq!(call.data.get("stage").unwrap(), "stopped");
            assert!(call.logging.is_none());
        } else {
            assert_eq!(call.logging.unwrap().litellm_call_id, "call-eval");
            assert_eq!(call.data.get("model").unwrap(), "selected");
            assert!(!call.data.contains_key("api_key"));
            assert!(!call.data.contains_key("api_base"));
        }
        self.caught.set(failure).unwrap();
        (StatusCode::CONFLICT, [("x-handled", "yes")], "handled").into_response()
    }
}

struct Deployment(String);

impl EvalDeployments for Deployment {
    fn credentials_for_id(&self, model: &str) -> Option<Object> {
        assert_eq!(model, "selected");
        let mut fields = Object::new();
        fields.insert("api_base".to_owned(), JsonValue::from(self.0.clone()));
        fields.insert("api_key".to_owned(), JsonValue::from("deployment-token"));
        Some(fields)
    }

    fn group_params(&self, _model: &str) -> Option<Object> {
        None
    }
}

impl BlockedModels for Calls {
    fn all_blocked(&self, model: &str, team: Option<&str>) -> bool {
        assert_eq!(team, Some("research"));
        assert_eq!(model, "selected");
        false
    }
}

fn app(deployment: Option<Deployment>) -> (Router, Arc<Calls>) {
    let calls = Arc::new(Calls::default());
    let routing = EvalCallRoute::new(
        deployment.map(|value| -> Arc<dyn EvalDeployments> { Arc::new(value) }),
        Arc::<Calls>::clone(&calls),
        None,
    );
    let router = routes(
        &state_for(&empty_config()),
        Arc::<Calls>::clone(&calls),
        Arc::new(routing),
        Arc::<Calls>::clone(&calls),
    );
    (router, calls)
}

fn request(method: Method, path: &str, body: &str) -> Request<Body> {
    let mut caller = master_caller();
    let key = caller.principal.source_key.0.as_ref().unwrap();
    caller.principal.source_key.0 = Some(with_team_id(key, "research"));
    Request::builder()
        .method(method)
        .uri(path)
        .extension(caller)
        .header("x-litellm-call-id", "call-eval")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

async fn inspect(incoming: Request<Body>) -> Observed {
    let (router, calls) = app(None);
    let response = router.oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(response.headers().get("x-handled").unwrap(), "yes");
    assert_eq!(
        to_bytes(response.into_body(), 128).await.unwrap(),
        "handled"
    );
    assert!(
        matches!(calls.caught.get(), Some(Failure::PreCall(PreCallFailure::Http { status: 409, detail })) if detail == "denied")
    );
    calls.admitted.get().unwrap().clone()
}

#[rstest]
#[case::update(Method::POST, ITEM, StatusCode::UNAUTHORIZED)]
#[case::delete(Method::DELETE, ITEM, StatusCode::UNAUTHORIZED)]
#[case::cancel(Method::POST, CANCEL, StatusCode::UNAUTHORIZED)]
#[case::get(Method::GET, ITEM, StatusCode::METHOD_NOT_ALLOWED)]
#[case::delete_cancel(Method::DELETE, CANCEL, StatusCode::METHOD_NOT_ALLOWED)]
#[case::collection(Method::POST, "/v1/evals", StatusCode::NOT_FOUND)]
#[case::no_version(Method::DELETE, "/evals/ev-123", StatusCode::NOT_FOUND)]
#[case::update_slash(Method::POST, "/v1/evals/ev-123/", StatusCode::NOT_FOUND)]
#[case::delete_slash(Method::DELETE, "/v1/evals/ev-123/", StatusCode::NOT_FOUND)]
#[case::cancel_slash(Method::POST, "/v1/evals/ev-123/cancel/", StatusCode::NOT_FOUND)]
#[tokio::test]
async fn http_routes(#[case] method: Method, #[case] path: &str, #[case] expected: StatusCode) {
    let (router, calls) = app(None);
    let incoming = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), expected);
    if matches!(
        expected,
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED
    ) {
        assert!(
            to_bytes(response.into_body(), 128)
                .await
                .unwrap()
                .is_empty()
        );
    }
    assert!(calls.admitted.get().is_none());
    assert!(calls.caught.get().is_none());
}

#[rstest]
#[case::body(r#"{"model":"body"}"#, "?model=query", "header", Some("body"))]
#[case::empty_body_model(r#"{"model":""}"#, "?model=query", "header", Some("query"))]
#[case::query("{}", "?model=first&model=the%2Fmodel", "header", Some("the/model"))]
#[case::null_body_model(r#"{"model":null}"#, "?model=", "header", Some("header"))]
#[case::header("", "", "header", Some("header"))]
#[case::empty_header("{}", "", "", None)]
#[case::empty_retained(r#"{"model":""}"#, "", "", Some(""))]
#[tokio::test]
async fn model_selection(
    #[case] body: &str,
    #[case] query: &str,
    #[case] header: &str,
    #[case] expected: Option<&str>,
) {
    let mut incoming = request(Method::POST, &format!("{ITEM}{query}"), body);
    incoming
        .headers_mut()
        .insert("x-litellm-model", header.parse().unwrap());
    let observed = inspect(incoming).await;
    assert_eq!(observed.model.as_deref(), expected);
    assert_eq!(
        observed.data.get("model"),
        expected.map(JsonValue::from).as_ref()
    );
}

#[rstest]
#[case::update(Method::POST, "/v1/evals/ev%20two", r#"{"eval_id":"body"}"#, "ev two")]
#[case::delete(Method::DELETE, ITEM, r#"{"eval_id":null}"#, "ev-123")]
#[case::cancel(Method::POST, CANCEL, r#"{"eval_id":{"invalid":"ignored"}}"#, "ev-123")]
#[tokio::test]
async fn path_id_override(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &str,
    #[case] expected: &str,
) {
    let observed = inspect(request(method, path, body)).await;
    assert_eq!(observed.data.get("eval_id").unwrap(), expected);
}

#[rstest]
#[case::null(
    Method::POST,
    ITEM,
    r#"{"custom_llm_provider":null}"#,
    "",
    JsonValue::Null
)]
#[case::null_over_query(
    Method::DELETE,
    ITEM,
    r#"{"custom_llm_provider":null}"#,
    "?custom_llm_provider=azure",
    JsonValue::Null
)]
#[case::body(
    Method::POST,
    CANCEL,
    r#"{"custom_llm_provider":"other"}"#,
    "?custom_llm_provider=azure",
    JsonValue::from("other")
)]
#[case::empty(
    Method::POST,
    ITEM,
    r#"{"custom_llm_provider":""}"#,
    "",
    JsonValue::from("")
)]
#[case::query(
    Method::DELETE,
    ITEM,
    "",
    "?custom_llm_provider=azure",
    JsonValue::from("azure")
)]
#[case::empty_query(
    Method::POST,
    CANCEL,
    "{}",
    "?custom_llm_provider=",
    JsonValue::from("")
)]
#[tokio::test]
async fn provider_null_handling(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &str,
    #[case] query: &str,
    #[case] expected: JsonValue,
) {
    let observed = inspect(request(method, &format!("{path}{query}"), body)).await;
    assert_eq!(observed.data.get("custom_llm_provider"), Some(&expected));
}

#[rstest]
#[case::update(Method::POST, ITEM)]
#[case::delete(Method::DELETE, ITEM)]
#[case::cancel(Method::POST, CANCEL)]
#[tokio::test]
async fn optional_body(#[case] method: Method, #[case] path: &str) {
    let observed = inspect(request(method, path, "")).await;
    assert_eq!(observed.model, None);
    assert_eq!(
        observed.data,
        serde_json::from_str::<Object>(r#"{"eval_id":"ev-123","custom_llm_provider":"openai"}"#)
            .unwrap()
    );
}

#[rstest]
#[case::update(Method::POST, ITEM, "{", "valid JSON")]
#[case::delete(Method::DELETE, ITEM, " ", "valid JSON")]
#[case::cancel(Method::POST, CANCEL, "{}bad", "valid JSON")]
#[case::array(Method::POST, ITEM, "[]", "object")]
#[case::null(Method::DELETE, ITEM, "null", "object")]
#[case::scalar(Method::POST, CANCEL, "1", "object")]
#[tokio::test]
async fn malformed_body(
    #[case] method: Method,
    #[case] path: &str,
    #[case] body: &str,
    #[case] detail: &str,
) {
    let (router, calls) = app(None);
    let response = router.oneshot(request(method, path, body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 1024).await.unwrap();
    let value: JsonValue = serde_json::from_slice(&bytes).unwrap();
    let error = value.get("error").unwrap();
    assert_eq!(error.get("type").unwrap(), "invalid_request_error");
    assert_eq!(error.get("param").unwrap(), "request_body");
    assert_eq!(error.get("code").unwrap(), "400");
    assert!(
        error
            .get("message")
            .unwrap()
            .as_str()
            .unwrap()
            .contains(detail)
    );
    assert!(calls.admitted.get().is_none());
    assert!(calls.caught.get().is_none());
}

#[rstest]
#[case::update(Method::POST, ITEM, "aupdate_eval")]
#[case::delete(Method::DELETE, ITEM, "adelete_eval")]
#[case::cancel(Method::POST, CANCEL, "acancel_eval")]
#[tokio::test]
async fn processor_delegation(#[case] method: Method, #[case] path: &str, #[case] route: &str) {
    let incoming = request(method, path, r#"{"model":"request","other":"kept"}"#);
    let observed = inspect(incoming).await;
    assert_eq!(observed.route, route);
    assert_eq!(observed.model.as_deref(), Some("request"));
    assert_eq!(observed.data.get("other").unwrap(), "kept");
}

fn proceed(method: Method, path: &str, body: &str) -> Request<Body> {
    let mut incoming = request(method, path, body);
    incoming
        .headers_mut()
        .insert("x-continue", "yes".parse().unwrap());
    incoming
}

async fn finish(server: Serving) -> Captured {
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || server.finish());
    tasks.join_next().await.unwrap().unwrap().unwrap()
}

mod error_handling {
    use super::{
        Body, CANCEL, Deployment, Duration, EvalRouteError, Failure, ITEM, Method, StatusCode, app,
        empty_config, finish, inspect, io, proceed, reply, request, rstest, serve, state_for,
        stream, to_bytes,
    };
    use tower::ServiceExt as _;

    #[tokio::test]
    async fn pre_call_failure() {
        let observed = inspect(request(Method::POST, ITEM, "{}")).await;
        assert_eq!(observed.route, "aupdate_eval");
    }

    #[tokio::test]
    async fn wrong_model_type_kept_for_validation() {
        let observed = inspect(request(
            Method::DELETE,
            "/v1/evals/ev-123?model=query",
            r#"{"model":9}"#,
        ))
        .await;
        assert_eq!(observed.model, None);
        assert_eq!(observed.data.get("model").unwrap(), 9_u8);
    }

    #[tokio::test]
    async fn invalid_argument() {
        let (router, calls) = app(Some(Deployment(String::new())));
        let response = router
            .oneshot(proceed(Method::POST, ITEM, r#"{"name":5}"#))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(
            matches!(calls.caught.get(), Some(Failure::BadArguments(error)) if error.path().to_string() == "name")
        );
    }

    #[tokio::test]
    async fn invalid_timeout() {
        let (router, calls) = app(Some(Deployment(String::new())));
        let response = router
            .oneshot(proceed(Method::POST, CANCEL, r#"{"timeout":-1}"#))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(matches!(calls.caught.get(), Some(Failure::Timeout(_))));
    }

    #[rstest]
    #[case::delete(Method::DELETE, ITEM)]
    #[case::cancel(Method::POST, CANCEL)]
    #[tokio::test]
    async fn unsupported_provider(#[case] method: Method, #[case] path: &str) {
        let (router, calls) = app(Some(Deployment(String::new())));
        let response = router
            .oneshot(proceed(method, path, r#"{"custom_llm_provider":"azure"}"#))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        let Some(Failure::Lifecycle(failure)) = calls.caught.get() else {
            panic!("expected a lifecycle failure");
        };
        assert_eq!(failure.class.metadata().status_code, 400);
        assert!(failure.error.to_string().contains("azure"));
    }

    #[tokio::test]
    async fn unreadable_stream() {
        let (router, calls) = app(None);
        let mut incoming = request(Method::POST, ITEM, "");
        let chunks = [Ok("{"), Err(io::Error::other("broken body"))];
        *incoming.body_mut() = Body::from_stream(stream::iter(chunks));
        let response = router.oneshot(incoming).await.unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            to_bytes(response.into_body(), 128).await.unwrap(),
            "Failed to buffer the request body"
        );
        assert!(calls.admitted.get().is_none());
        assert!(calls.caught.get().is_none());
    }

    #[tokio::test]
    async fn oversized_body() {
        let (router, calls) = app(None);
        let mut incoming = request(Method::DELETE, ITEM, "");
        let mut config = empty_config();
        config.sections.request_size_limit.max_request_size_mb = Some(0.5_f64);
        incoming.extensions_mut().insert(state_for(&config));
        *incoming.body_mut() = Body::from(vec![b' '; 524_289]);
        let response = router.oneshot(incoming).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert!(calls.admitted.get().is_none());
        assert!(calls.caught.get().is_none());
    }

    #[tokio::test]
    async fn caller_destination() {
        let (router, calls) = app(None);
        let response = router
            .oneshot(proceed(
                Method::DELETE,
                ITEM,
                r#"{"api_base":"https://example.org"}"#,
            ))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert!(calls.caught.get().is_none());
    }

    #[rstest]
    #[case::update(Method::POST, ITEM, "aupdate_eval")]
    #[case::delete(Method::DELETE, ITEM, "adelete_eval")]
    #[case::cancel(Method::POST, CANCEL, "acancel_eval")]
    #[tokio::test]
    async fn routing_failure(#[case] method: Method, #[case] path: &str, #[case] expected: &str) {
        let (router, calls) = app(Some(Deployment(String::new())));
        let response = router
            .oneshot(proceed(method, path, r#"{"user_config":{}}"#))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert!(
            matches!(calls.caught.get(), Some(Failure::Route(EvalRouteError::RouterMethodMissing {route_type})) if *route_type == expected)
        );
    }

    #[rstest]
    #[case::update(Method::POST, ITEM, "aupdate_eval")]
    #[case::delete(Method::DELETE, ITEM, "adelete_eval")]
    #[case::cancel(Method::POST, CANCEL, "acancel_eval")]
    #[tokio::test]
    async fn provider_failure(#[case] method: Method, #[case] path: &str, #[case] route: &str) {
        let server = serve(
            reply(
                "401 Unauthorized",
                &[("content-type", "application/json")],
                r#"{"error":{"message":"unauthorized"}}"#,
            ),
            Duration::ZERO,
        )
        .unwrap();
        let (router, calls) = app(Some(Deployment(format!("http://{}", server.address))));
        let response = router.oneshot(proceed(method, path, "{}")).await.unwrap();
        assert_eq!(response.headers().get("x-handled").unwrap(), "yes");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(calls.admitted.get().unwrap().route, route);
        let class = match calls.caught.get().unwrap() {
            Failure::Update(failure) => &failure.class,
            Failure::Lifecycle(failure) => &failure.class,
            Failure::PreCall(_)
            | Failure::Route(_)
            | Failure::Key(_)
            | Failure::BadArguments(_)
            | Failure::Timeout(_)
            | Failure::Logging(_) => panic!("expected an SDK exception"),
        };
        assert_eq!(class.metadata().status_code, 401);
        assert!(finish(server).await.line.contains(path));
    }
}

#[rstest]
#[case::update(Method::POST, ITEM, UPDATED, r#"{"id":"ev-123","object":"eval","created_at":45,"updated_at":null,"name":"after","data_source_config":{},"testing_criteria":[],"metadata":null}"#)]
#[case::delete(
    Method::DELETE,
    ITEM,
    DELETED,
    r#"{"eval_id":"ev-123","object":"eval.deleted","deleted":true}"#
)]
#[case::cancel(
    Method::POST,
    CANCEL,
    CANCELLED,
    r#"{"id":"ev-123","object":"eval","status":"cancelled"}"#
)]
#[tokio::test]
async fn response_contracts(
    #[case] method: Method,
    #[case] path: &str,
    #[case] answer: &str,
    #[case] expected: &str,
) {
    let server = serve(
        reply("200 OK", &[("content-type", "application/json")], answer),
        Duration::ZERO,
    )
    .unwrap();
    let (router, calls) = app(Some(Deployment(format!("http://{}", server.address))));
    let payload = r#"{"eval_id":"wrong","model":"before","timeout":8,"extra_headers":{"x-extra":"forwarded"},"name":"new","metadata":{"topic":"abc","headers":"private"},"extra_body":{"choice":true},"custom_llm_provider":null}"#;
    let incoming = proceed(method.clone(), path, payload);
    let response = router.oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get("x-litellm-call-id").unwrap(),
        "call-eval"
    );
    assert_eq!(
        response.headers().get("x-litellm-version").unwrap(),
        env!("CARGO_PKG_VERSION")
    );
    let bytes = to_bytes(response.into_body(), 2048).await.unwrap();
    assert_eq!(bytes.as_ref(), expected.as_bytes());
    assert!(calls.caught.get().is_none());
    let wire = finish(server).await;
    assert_wire(&wire, &method, path);
}

fn assert_wire(wire: &Captured, method: &Method, path: &str) {
    assert_eq!(wire.line, format!("{method} {path} HTTP/1.1"));
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("authorization: bearer deployment-token")
    );
    assert!(
        wire.head
            .to_ascii_lowercase()
            .contains("x-extra: forwarded")
    );
    if path == CANCEL {
        assert_eq!(wire.body, "{}");
    } else if *method == Method::DELETE {
        assert!(wire.body.is_empty());
    } else {
        let fields: Object = serde_json::from_str(&wire.body).unwrap();
        assert_eq!(fields.get("name").unwrap(), "new");
        assert_eq!(fields.get("choice"), Some(&JsonValue::Bool(true)));
        let metadata = fields.get("metadata").unwrap();
        assert_eq!(metadata.get("topic").unwrap(), "abc");
        assert!(metadata.get("headers").is_none());
        assert!(!fields.contains_key("eval_id"));
    }
}
