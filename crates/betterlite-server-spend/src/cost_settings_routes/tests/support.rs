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
    ConfigSnapshot::from_values(entries.into_iter().collect())
}

pub(crate) async fn send(
    port: &Arc<FakeOverlayPort>,
    method: Method,
    path: &str,
    body: Option<JsonValue>,
    authorized: bool,
) -> (StatusCode, JsonValue) {
    let mut request = Request::builder().method(method).uri(path);
    if authorized {
        request = request.extension(master_caller());
    }
    let request = match body {
        Some(value) => request
            .header("content-type", "application/json")
            .body(Body::from(value.to_string())),
        None => request.body(Body::empty()),
    };
    let request = request.unwrap();
    let overlay: Arc<dyn ConfigOverlayPort> = Arc::clone(port);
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
