#![cfg(test)]

use std::future::ready;

use axum::http::{Method, StatusCode};
use betterlite_server_base::auth_context::testing::master_caller;
use futures_util::FutureExt as _;

use super::super::mount;
use super::{GET, request, send};

#[tokio::test]
async fn missing_key_precedes_failure() {
    let app = mount(ready(None).boxed().shared());
    let (_, denied) = send(app, request(Method::GET, GET), StatusCode::UNAUTHORIZED).await;
    assert_eq!(denied.pointer("/error/code").unwrap(), "401");
}

#[tokio::test]
async fn unavailable_runtime() {
    let app = mount(ready(None).boxed().shared());
    let mut call = request(Method::GET, GET);
    call.extensions_mut().insert(master_caller());
    let (_, failed) = send(app, call, StatusCode::INTERNAL_SERVER_ERROR).await;
    assert_eq!(
        failed.pointer("/error/type").unwrap(),
        "internal_server_error"
    );
}
