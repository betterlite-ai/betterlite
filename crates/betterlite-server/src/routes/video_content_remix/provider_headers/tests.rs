#![cfg(test)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use axum::response::Response;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::sections::settings::JsonValue;
use betterlite_context::call_context::{CallContext, CallInputs};
use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use betterlite_core::api::video_router_calls::calls::{VideoRouterCalls, VideoRouterError};
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoCallKind};
use betterlite_core::dispatch::error::DispatchError;
use betterlite_core::dispatch::video_content;
use betterlite_core::operation::video_content::{Direct, VideoContentRequest};
use betterlite_core::operation::video_generation::Job;
use betterlite_error::error::{ErrorClass, details::ResponseDetails};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
use betterlite_openai::videos::VideoOptions;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::proxy_router::router::ProxyRouter;
use crate::routes::tests::{router, state_for};

fn content_app(yaml: &str) -> Router {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(yaml)
    .unwrap();
    let state = state_for(&config);
    let parts = RouterParts::from_config(&config, false, RouterConstruction::default());
    assert!(
        state
            .shared
            .router
            .install(ProxyRouter::build(parts).unwrap())
    );
    router(state, Router::new(), Router::new())
}

fn content_request(provider: &str, model: &str) -> Request<Body> {
    let id = encode_video_id_with_provider("video_1", provider, Some(model));
    Request::builder()
        .method(Method::GET)
        .uri(format!("/videos/{id}/content"))
        .header("authorization", "Bearer sk-master")
        .body(Body::empty())
        .unwrap()
}

fn header<'headers>(headers: &'headers HeaderMap, name: &str) -> Option<&'headers str> {
    headers.get(name).map(|value| value.to_str().unwrap())
}

fn fal_yaml(address: SocketAddr) -> String {
    format!(
        "general_settings:\n  master_key: sk-master\nmodel_list:\n  - model_name: fal-ai/demo\n    litellm_params: {{model: fal_ai/fal-ai/demo, api_key: provider, api_base: 'http://{address}', timeout: 120}}\n    model_info: {{id: media-0}}\n"
    )
}

fn runway_yaml(address: SocketAddr) -> String {
    format!(
        "general_settings:\n  master_key: sk-master\nmodel_list:\n  - model_name: gen4_turbo\n    litellm_params: {{model: runwayml/gen4_turbo, api_key: provider, api_base: 'http://{address}', timeout: 120}}\n    model_info: {{id: media-0}}\n"
    )
}

fn fal_artifact_queue(address: SocketAddr) -> Serving {
    let url = format!("http://{address}/movie");
    serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            &format!(r#"{{"video":{{"url":"{url}"}}}}"#),
        ),
        Duration::ZERO,
    )
    .unwrap()
}

fn assert_provider_headers(headers: &HeaderMap, id: &str, remaining: &str) {
    assert_eq!(header(headers, "llm_provider-x-request-id"), Some(id));
    assert_eq!(
        header(headers, "x-ratelimit-remaining-requests"),
        Some(remaining)
    );
    assert!(headers.contains_key("x-litellm-call-id"));
    assert!(!headers.contains_key("x-request-id"));
}

#[tokio::test]
async fn fal_result_failure_keeps_provider_headers() {
    let queue = serve(
        reply(
            "404 Not Found",
            &[
                ("content-type", "application/json"),
                ("x-request-id", "fal-result"),
                ("x-ratelimit-remaining-requests", "7"),
                ("x-info", "a"),
                ("x-info", "b"),
                ("set-cookie", "secret=1"),
                ("access-control-allow-origin", "*"),
            ],
            r#"{"detail":"missing"}"#,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let app = content_app(&fal_yaml(queue.address));
    let response = app
        .oneshot(content_request("fal_ai", "fal-ai/demo"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let headers = response.headers();
    assert_provider_headers(headers, "fal-result", "7");
    assert_eq!(header(headers, "llm_provider-x-info"), Some("a, b"));
    assert!(!headers.contains_key("set-cookie"));
    assert!(!headers.contains_key("llm_provider-set-cookie"));
    assert!(!headers.contains_key("llm_provider-access-control-allow-origin"));
    assert_eq!(
        queue.finish().unwrap().line,
        "GET /fal-ai/demo/requests/video_1 HTTP/1.1"
    );
}

#[tokio::test]
async fn fal_artifact_failure_keeps_provider_headers() {
    let artifact = serve(
        reply(
            "403 Forbidden",
            &[
                ("content-type", "text/plain"),
                ("x-request-id", "fal-artifact"),
                ("x-ratelimit-remaining-requests", "9"),
                ("x-info", "first"),
                ("x-info", "second"),
            ],
            "denied",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let queue = fal_artifact_queue(artifact.address);
    let app = content_app(&fal_yaml(queue.address));
    let response = app
        .oneshot(content_request("fal_ai", "fal-ai/demo"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let headers = response.headers();
    assert_provider_headers(headers, "fal-artifact", "9");
    assert_eq!(
        header(headers, "llm_provider-x-info"),
        Some("first, second")
    );
    assert_eq!(
        queue.finish().unwrap().line,
        "GET /fal-ai/demo/requests/video_1 HTTP/1.1"
    );
    assert_eq!(artifact.finish().unwrap().line, "GET /movie HTTP/1.1");
}

#[tokio::test]
async fn fal_artifact_decode_failure_has_no_provider_headers() {
    let artifact = serve(
        reply(
            "504 Gateway Timeout",
            &[
                ("content-type", "text/plain; charset=utf-32"),
                ("x-request-id", "fal-artifact"),
                ("x-ratelimit-remaining-requests", "9"),
            ],
            "body",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let queue = fal_artifact_queue(artifact.address);
    let app = content_app(&fal_yaml(queue.address));
    let response = app
        .oneshot(content_request("fal_ai", "fal-ai/demo"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let headers = response.headers().clone();
    assert!(headers.contains_key("x-litellm-call-id"));
    assert!(!headers.contains_key("x-request-id"));
    assert!(!headers.contains_key("llm_provider-x-request-id"));
    assert!(!headers.contains_key("x-ratelimit-remaining-requests"));
    assert_eq!(
        queue.finish().unwrap().line,
        "GET /fal-ai/demo/requests/video_1 HTTP/1.1"
    );
    assert_eq!(artifact.finish().unwrap().line, "GET /movie HTTP/1.1");
}

#[tokio::test]
async fn fal_artifact_pending_buffer_failure_has_no_provider_headers() {
    let artifact = serve(
        reply(
            "504 Gateway Timeout",
            &[
                ("content-type", "text/plain; charset=iso2022_jp"),
                ("x-request-id", "fal-artifact"),
                ("x-ratelimit-remaining-requests", "9"),
            ],
            "\x1b&@xxxxxx",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let queue = fal_artifact_queue(artifact.address);
    let app = content_app(&fal_yaml(queue.address));
    let response = app
        .oneshot(content_request("fal_ai", "fal-ai/demo"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let headers = response.headers().clone();
    assert!(headers.contains_key("x-litellm-call-id"));
    assert!(!headers.contains_key("x-request-id"));
    assert!(!headers.contains_key("llm_provider-x-request-id"));
    assert!(!headers.contains_key("x-ratelimit-remaining-requests"));
    assert_eq!(
        queue.finish().unwrap().line,
        "GET /fal-ai/demo/requests/video_1 HTTP/1.1"
    );
    assert_eq!(artifact.finish().unwrap().line, "GET /movie HTTP/1.1");
}

async fn fal_charset_response(body: &str) -> Response {
    let artifact = serve(
        reply(
            "504 Gateway Timeout",
            &[
                (
                    "content-type",
                    "text/plain; charset*=iso-2022-jp-2''%1B.J%1BN!",
                ),
                ("x-request-id", "fal-artifact"),
                ("x-ratelimit-remaining-requests", "9"),
            ],
            body,
        ),
        Duration::ZERO,
    )
    .unwrap();
    let queue = fal_artifact_queue(artifact.address);
    let app = content_app(&fal_yaml(queue.address));
    let response = app
        .oneshot(content_request("fal_ai", "fal-ai/demo"))
        .await
        .unwrap();
    assert_eq!(
        queue.finish().unwrap().line,
        "GET /fal-ai/demo/requests/video_1 HTTP/1.1"
    );
    assert_eq!(artifact.finish().unwrap().line, "GET /movie HTTP/1.1");
    response
}

#[tokio::test]
async fn fal_artifact_fatal_parameter_charset_has_no_provider_headers() {
    let response = fal_charset_response("Bad gateway").await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let headers = response.headers().clone();
    assert!(headers.contains_key("x-litellm-call-id"));
    assert!(!headers.contains_key("x-request-id"));
    assert!(!headers.contains_key("llm_provider-x-request-id"));
    assert!(!headers.contains_key("x-ratelimit-remaining-requests"));
}

#[tokio::test]
async fn fal_empty_artifact_skips_charset_and_keeps_provider_headers() {
    let response = fal_charset_response("").await;
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_provider_headers(response.headers(), "fal-artifact", "9");
}

#[tokio::test]
async fn runway_artifact_failure_keeps_provider_headers() {
    let artifact = serve(
        reply(
            "403 Forbidden",
            &[
                ("content-type", "text/plain"),
                ("x-request-id", "runway-artifact"),
                ("x-ratelimit-remaining-requests", "4"),
            ],
            "denied",
        ),
        Duration::ZERO,
    )
    .unwrap();
    let url = format!("http://{}/movie", artifact.address);
    let queue = serve(
        reply(
            "200 OK",
            &[("content-type", "application/json")],
            &format!(r#"{{"id":"job","status":"SUCCEEDED","output":["{url}"]}}"#),
        ),
        Duration::ZERO,
    )
    .unwrap();
    let app = content_app(&runway_yaml(queue.address));
    let response = app
        .oneshot(content_request("runwayml", "gen4_turbo"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_provider_headers(response.headers(), "runway-artifact", "4");
    assert_eq!(queue.finish().unwrap().line, "GET /tasks/video_1 HTTP/1.1");
    assert_eq!(artifact.finish().unwrap().line, "GET /movie HTTP/1.1");
}

struct FailingDirect {
    headers: BTreeMap<String, String>,
}

#[async_trait]
impl Direct for FailingDirect {
    async fn content(&self, _fields: VideoOptions) -> Result<Vec<u8>, VideoRouterError> {
        Err(VideoRouterError::MappedWithHeaders {
            class: ErrorClass::NotFound(Box::new(ResponseDetails::for_provider(
                "gone".to_owned(),
                None,
                "fal_ai",
            ))),
            message: "gone".to_owned(),
            headers: self.headers.clone(),
        })
    }

    async fn remix(&self, _fields: VideoOptions) -> Result<JsonValue, VideoRouterError> {
        Err(VideoRouterError::not_found(VideoCallKind::Remix, "unused"))
    }

    async fn call(&self, _job: Job, _args: VideoCallArgs) -> Result<JsonValue, VideoRouterError> {
        Err(VideoRouterError::not_found(
            VideoCallKind::Generation,
            "unused",
        ))
    }
}

// the request carries no user_config, so the entry must never build a user router
struct NoUserRouter;

#[async_trait]
impl UserRouterPorts<dyn VideoRouterCalls> for NoUserRouter {
    async fn for_config(
        &self,
        _user_config: Json,
    ) -> Result<Arc<dyn VideoRouterCalls>, UserConfigRefusal> {
        panic!("a request without user_config built a user router")
    }
}

#[tokio::test]
async fn direct_content_rejection_keeps_headers() {
    let mut fields = VideoOptions::new();
    fields.insert("video_id".to_owned(), JsonValue::from("video_1"));
    fields.insert("custom_llm_provider".to_owned(), JsonValue::from("fal_ai"));
    let request = VideoContentRequest {
        fields,
        uploads: Vec::new(),
        team_id: None,
        admin_without_team: false,
        user_model: Some("user".to_owned()),
        view: None,
        router: None,
        users: Arc::new(NoUserRouter),
        direct: Arc::new(FailingDirect {
            headers: BTreeMap::from([("x-request-id".to_owned(), "direct-id".to_owned())]),
        }),
    };
    let context = CallContext::start(CallInputs {
        now: SystemTime::now,
        id: Uuid::nil,
        deadline: None,
        privacy: false,
    });
    let Err(rejection) = video_content::execute_with_headers(request, &context).await else {
        panic!("expected a direct content rejection")
    };
    let rejected = *rejection;
    let error = rejected.error;
    let headers = rejected.headers;
    assert_eq!(headers["x-request-id"], "direct-id");
    assert!(
        matches!(error, DispatchError::Rejected { status: 404, message, .. } if message == "gone")
    );
}
