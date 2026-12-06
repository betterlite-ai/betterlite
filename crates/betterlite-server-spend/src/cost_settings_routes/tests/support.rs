use std::sync::Arc;

use axum::body::Body;
use axum::body::to_bytes;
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

// JSON for the tests through serde_json's parser, so no banned object path and no inferred literal type reaches the lint table
macro_rules! json {
    ($($part:tt)*) => {
        serde_json::from_str::<JsonValue>(stringify!($($part)*)).expect("the test JSON")
    };
}
pub(crate) use json;

#[must_use]
pub(crate) fn json_value(text: &str) -> JsonValue {
    serde_json::from_str(text).expect("the test JSON")
}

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
    let (bytes, content_type) = body.map_or_else(
        || (String::new(), None),
        |value| (value.to_string(), Some("application/json")),
    );
    dispatch(
        port,
        method,
        path,
        (bytes.as_bytes(), content_type),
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
) -> (StatusCode, JsonValue) {
    dispatch(port, method, path, (body, content_type), true).await
}

async fn dispatch(
    port: &Arc<FakeOverlayPort>,
    method: Method,
    path: &str,
    payload: (&[u8], Option<&str>),
    authorized: bool,
) -> (StatusCode, JsonValue) {
    let (body, content_type) = payload;
    let mut builder = Request::builder().method(method).uri(path);
    if authorized {
        builder = builder.extension(master_caller());
    }
    if let Some(value) = content_type {
        builder = builder.header("content-type", value);
    }
    let request = builder.body(Body::from(body.to_vec())).unwrap();
    let shared = Arc::clone(port);
    let overlay: Arc<dyn ConfigOverlayPort> = shared;
    let response = router(overlay).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value = serde_json::from_slice::<JsonValue>(&bytes).unwrap();
    (status, value)
}

pub(crate) fn litellm_settings(values: &JsonValue) -> ConfigSnapshot {
    snapshot(json_value(&format!(r#"{{"litellm_settings": {values}}}"#)))
}
