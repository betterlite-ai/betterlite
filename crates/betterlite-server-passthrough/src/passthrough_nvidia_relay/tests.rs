#![cfg(test)]

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{StatusCode, header::CONTENT_TYPE};
use axum::response::Response;
use betterlite_config::sections::assistant_keepalive::PingSetting;
use betterlite_core::api::request_body::JsonObject;
use serde::Deserialize;
use tower::ServiceExt as _;

use super::{
    ModelListPort, NvidiaDeployment, NvidiaRelayCall, NvidiaRelayPort, NvidiaRouteDeps, REJECTION,
    RequestBodyError, RequestBodyPort, nvidia_nim_proxy_route, nvidia_nim_router,
    relay_nvidia_nim_request,
};
use crate::passthrough_openai_routes::tests::testing::user_key;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn request(method: &str, uri: &str) -> Request {
    Request::builder()
        .method(method)
        .uri(uri)
        .body(Body::empty())
        .expect("the test request builds")
}

fn body(text: &str) -> JsonObject {
    serde_json::from_str(text).expect("the test body parses")
}

fn deployment(model_name: &str, provider: Option<&str>, model: Option<&str>) -> NvidiaDeployment {
    NvidiaDeployment {
        model_name: model_name.to_owned(),
        custom_llm_provider: provider.map(str::to_owned),
        model: model.map(str::to_owned),
    }
}

struct StaticModelList {
    deployments: Vec<NvidiaDeployment>,
}

impl ModelListPort for StaticModelList {
    fn model_list(&self) -> Vec<NvidiaDeployment> {
        self.deployments.clone()
    }
}

fn nim_router() -> Arc<dyn ModelListPort> {
    Arc::new(StaticModelList {
        deployments: vec![deployment(
            "nim-group",
            Some("nvidia_nim"),
            Some("nvidia_nim/ocr"),
        )],
    })
}

struct StaticBody {
    body: Result<JsonObject, String>,
}

#[async_trait]
impl RequestBodyPort for StaticBody {
    async fn request_body(&self, _request: &mut Request) -> Result<JsonObject, RequestBodyError> {
        match &self.body {
            Ok(body) => Ok(body.clone()),
            Err(message) => Err(RequestBodyError {
                message: message.clone(),
            }),
        }
    }
}

fn body_port(body: JsonObject) -> Arc<dyn RequestBodyPort> {
    Arc::new(StaticBody { body: Ok(body) })
}

#[derive(Clone, Debug)]
struct Recorded {
    model_group: String,
    endpoint: String,
    streaming: bool,
    body: JsonObject,
}

struct ScriptedRelay {
    streaming: bool,
    delay: Option<Duration>,
    calls: Mutex<Vec<Recorded>>,
}

impl ScriptedRelay {
    fn new(streaming: bool) -> Self {
        Self {
            streaming,
            delay: None,
            calls: Mutex::new(Vec::new()),
        }
    }

    fn slow(streaming: bool) -> Self {
        Self {
            streaming,
            delay: Some(Duration::from_secs(2)),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<Recorded> {
        lock(&self.calls).clone()
    }
}

#[async_trait]
impl NvidiaRelayPort for ScriptedRelay {
    fn is_streaming(&self, _body: &JsonObject) -> bool {
        self.streaming
    }

    async fn relay(&self, call: NvidiaRelayCall) -> Response {
        if let Some(delay) = self.delay {
            tokio::time::sleep(delay).await;
        }
        lock(&self.calls).push(Recorded {
            model_group: call.model_group,
            endpoint: call.endpoint,
            streaming: call.streaming,
            body: call.body,
        });
        Response::builder()
            .status(StatusCode::OK)
            .header("x-relayed", "1")
            .body(Body::empty())
            .expect("the fake response builds")
    }
}

fn deps(
    router: Option<Arc<dyn ModelListPort>>,
    body: Arc<dyn RequestBodyPort>,
    relay: &Arc<ScriptedRelay>,
    ping: Option<PingSetting>,
) -> NvidiaRouteDeps {
    let relay_port: Arc<dyn NvidiaRelayPort> = Arc::clone(relay);
    NvidiaRouteDeps {
        router,
        body,
        relay: relay_port,
        ping_interval_seconds: ping,
    }
}

#[derive(Deserialize)]
struct RejectionEnvelope {
    detail: RejectionDetail,
}

#[derive(Deserialize)]
struct RejectionDetail {
    error: String,
}

async fn rejection_error(response: Response) -> String {
    let bytes = to_bytes(response.into_body(), 1_048_576)
        .await
        .expect("the rejection body reads");
    let envelope: RejectionEnvelope =
        serde_json::from_slice(&bytes).expect("the rejection body parses");
    envelope.detail.error
}

#[tokio::test]
async fn nvidia_relay_rejects_a_missing_router() {
    let relay = Arc::new(ScriptedRelay::new(false));
    let route_deps = deps(None, body_port(body("{}")), &relay, None);
    let response = relay_nvidia_nim_request(
        &route_deps,
        "nim-group/v1/infer",
        request("POST", "/nvidia_nim/nim-group/v1/infer"),
        &body("{}"),
        &user_key().expect("the test key builds"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(rejection_error(response).await, REJECTION);
    assert!(relay.calls().is_empty());
}

#[tokio::test]
async fn nvidia_relay_rejects_a_group_without_nim_deployments() {
    let router: Arc<dyn ModelListPort> = Arc::new(StaticModelList {
        deployments: vec![deployment(
            "other-group",
            Some("openai"),
            Some("openai/gpt-4o"),
        )],
    });
    let relay = Arc::new(ScriptedRelay::new(false));
    let route_deps = deps(Some(router), body_port(body("{}")), &relay, None);
    let response = relay_nvidia_nim_request(
        &route_deps,
        "other-group/v1/infer",
        request("POST", "/nvidia_nim/other-group/v1/infer"),
        &body("{}"),
        &user_key().expect("the test key builds"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert!(relay.calls().is_empty());
}

#[tokio::test]
async fn nvidia_relay_keeps_the_endpoint_and_body() {
    let relay = Arc::new(ScriptedRelay::new(false));
    let route_deps = deps(
        Some(nim_router()),
        body_port(body("{}")),
        &relay,
        Some(PingSetting::Seconds(1.0)),
    );
    let payload = body(r#"{"input": "x"}"#);
    let response = relay_nvidia_nim_request(
        &route_deps,
        "nim-group/v1/infer",
        request("POST", "/nvidia_nim/nim-group/v1/infer"),
        &payload,
        &user_key().expect("the test key builds"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get("x-relayed")
            .and_then(|value| value.to_str().ok()),
        Some("1")
    );
    let calls = relay.calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].model_group, "nim-group");
    assert_eq!(calls[0].endpoint, "nim-group/v1/infer");
    assert!(!calls[0].streaming);
    assert_eq!(calls[0].body, payload);
}

#[tokio::test(start_paused = true)]
async fn nvidia_relay_opens_sse_for_a_slow_streaming_call() {
    let relay = Arc::new(ScriptedRelay::slow(true));
    let route_deps = deps(
        Some(nim_router()),
        body_port(body("{}")),
        &relay,
        Some(PingSetting::Seconds(1.0)),
    );
    let response = relay_nvidia_nim_request(
        &route_deps,
        "nim-group/v1/infer",
        request("POST", "/nvidia_nim/nim-group/v1/infer"),
        &body(r#"{"stream": true}"#),
        &user_key().expect("the test key builds"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    assert!(
        content_type.starts_with("text/event-stream"),
        "{content_type}"
    );
}

#[tokio::test]
async fn nvidia_proxy_route_reads_the_body_before_relaying() {
    let relay = Arc::new(ScriptedRelay::new(false));
    let route_deps = deps(
        Some(nim_router()),
        body_port(body(r#"{"input": "x"}"#)),
        &relay,
        None,
    );
    let response = nvidia_nim_proxy_route(
        "nim-group/v1/infer",
        request("POST", "/nvidia_nim/nim-group/v1/infer"),
        &user_key().expect("the test key builds"),
        &route_deps,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(relay.calls()[0].body, body(r#"{"input": "x"}"#));
}

#[tokio::test]
async fn nvidia_proxy_route_body_error_is_500() {
    let relay = Arc::new(ScriptedRelay::new(false));
    let failing_body: Arc<dyn RequestBodyPort> = Arc::new(StaticBody {
        body: Err("Unsupported content type: text/plain".to_owned()),
    });
    let route_deps = deps(Some(nim_router()), failing_body, &relay, None);
    let response = nvidia_nim_proxy_route(
        "nim-group/v1/infer",
        request("POST", "/nvidia_nim/nim-group/v1/infer"),
        &user_key().expect("the test key builds"),
        &route_deps,
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn nvidia_router_requires_authentication() {
    let relay = Arc::new(ScriptedRelay::new(false));
    let route_deps = Arc::new(deps(
        Some(nim_router()),
        body_port(body("{}")),
        &relay,
        None,
    ));
    let router: Router = nvidia_nim_router(route_deps);
    let response = router
        .oneshot(request("POST", "/nvidia_nim/nim-group/v1/infer"))
        .await
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(relay.calls().is_empty());
}

#[tokio::test]
async fn nvidia_router_forwards_authenticated_requests() {
    let relay = Arc::new(ScriptedRelay::new(false));
    let route_deps = Arc::new(deps(
        Some(nim_router()),
        body_port(body("{}")),
        &relay,
        None,
    ));
    let router: Router = nvidia_nim_router(route_deps);
    let mut incoming = request("POST", "/nvidia_nim/nim-group/v1/infer");
    incoming
        .extensions_mut()
        .insert(user_key().expect("the test key builds"));
    let response = router.oneshot(incoming).await.expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(relay.calls().len(), 1);
    assert_eq!(relay.calls()[0].endpoint, "nim-group/v1/infer");
}
