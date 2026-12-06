use std::sync::Arc;

use axum::body::Body;
use axum::http::Method;
use axum::http::Request;
use axum::http::StatusCode;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::auth_context::testing::master_caller;
use tower::ServiceExt as _;

use crate::cost_settings_routes::port::ConfigOverlayPort;
use crate::cost_settings_routes::port::ConfigSnapshot;
use crate::cost_settings_routes::routes::router;
use crate::cost_settings_routes::testing::FakeOverlayPort;

pub(crate) fn snapshot(values: JsonValue) -> ConfigSnapshot {
    let JsonValue::Object(entries) = values else {
        panic!("a snapshot is a JSON object");
    };
    ConfigSnapshot {
        values: entries.into_iter().collect(),
        baseline: None,
    }
}

pub(crate) async fn send(
    port: &Arc<FakeOverlayPort>,
    method: Method,
    path: &str,
    body: Option<JsonValue>,
    authorized: bool,
) -> (StatusCode, JsonValue) {
    let (bytes, content_type) = match body {
        Some(value) => (value.to_string(), Some("application/json")),
        None => (String::new(), None),
    };
    send_bytes(
        port,
        method,
        path,
        bytes.as_bytes(),
        content_type,
        authorized,
    )
    .await
}

pub(crate) async fn send_bytes(
    port: &Arc<FakeOverlayPort>,
    method: Method,
    path: &str,
    body: &[u8],
    content_type: Option<&str>,
    authorized: bool,
) -> (StatusCode, JsonValue) {
    let mut request = Request::builder().method(method).uri(path);
    if authorized {
        request = request.extension(master_caller());
    }
    if let Some(value) = content_type {
        request = request.header("content-type", value);
    }
    let request = request.body(Body::from(body.to_vec())).unwrap();
    let shared = Arc::clone(port);
    let overlay: Arc<dyn ConfigOverlayPort> = shared;
    let response = router(overlay).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice::<JsonValue>(&bytes).unwrap();
    (status, value)
}

pub(crate) fn litellm_settings(values: JsonValue) -> ConfigSnapshot {
    snapshot(serde_json::json!({ "litellm_settings": values }))
}
