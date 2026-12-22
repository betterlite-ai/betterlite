#![cfg(test)]

use std::future::ready;
use std::sync::Arc;

use axum::http::{Method, StatusCode};
use betterlite_server_base::auth_context::testing::master_caller;
use futures_util::FutureExt as _;

use super::super::mount;
use super::{GET, for_test, request, send};

#[tokio::test]
async fn initialize_after_authentication() {
    let pending = async { Some(Arc::new(for_test(None))) }.boxed().shared();
    let app = mount(pending.clone());
    assert!(pending.peek().is_none());
    let (_, denied) = send(
        app.clone(),
        request(Method::GET, GET),
        StatusCode::UNAUTHORIZED,
    )
    .await;
    assert_eq!(denied.pointer("/error/code").unwrap(), "401");
    assert!(pending.peek().is_none());
    let mut admitted = request(Method::GET, GET);
    admitted.extensions_mut().insert(master_caller());
    admitted
        .headers_mut()
        .insert("custom-llm-provider", "azure".parse().unwrap());
    let (_, processed) = send(app, admitted, StatusCode::CONFLICT).await;
    assert_eq!(processed.pointer("/error/message").unwrap(), "blocked");
    assert!(pending.peek().is_some());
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
