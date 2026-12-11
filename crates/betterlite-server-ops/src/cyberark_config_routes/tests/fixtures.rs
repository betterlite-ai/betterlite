#![cfg(test)]

pub(crate) use crate::cyberark_config_routes::testing::{Fixture, cipher};
use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_base::auth_context::testing::master_caller;
use tower::ServiceExt as _;

pub(crate) async fn request(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, JsonValue) {
    let reply = app
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("litellm-changed-by", "operator")
                .extension(master_caller())
                .body(Body::from(body.to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = reply.status().as_u16();
    let bytes = to_bytes(reply.into_body(), 0x0001_0000).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}
