#![cfg(test)]

use super::super::dispatch::azure::Grants;
use axum::Router;
use axum::http::StatusCode;
use betterlite_azure::azure_client_secret::transport::Clock as GrantClock;
use betterlite_azure::oidc_exchange::transport::Clock;
use rstest::rstest;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use tokio::runtime::Handle;
use tokio::sync::OnceCell;
use tower::ServiceExt as _;

use super::{
    DeleteState, OK, ServerState, answer_of, caller_through_key_stage, delete, deployment,
    gateway_in, pre_call_step, router, routes, seen_lines, upstream,
};
use crate::redis_cloud_auth::azure_http::AzureHttp;

fn configured(base: &str, host: &str, identity: bool) -> Arc<ServerState> {
    let settings = deployment("m", "d", base.trim_end_matches("/v1"))
        .replace(
            "openai/gpt-4o",
            "azure/gpt-4o\n      api_version: '2024-02-01'",
        )
        .replace(
            "api_key: sk-batch-read",
            "azure_ad_token: oidc/env/ASSERTION",
        );
    let mut environment = BTreeMap::from([
        ("AZURE_AUTHORITY_HOST".to_owned(), host.to_owned()),
        ("ASSERTION".to_owned(), "identity".to_owned()),
    ]);
    if identity {
        environment.insert("AZURE_TENANT_ID".to_owned(), "tenant".to_owned());
        environment.insert("AZURE_CLIENT_ID".to_owned(), "client".to_owned());
    }
    gateway_in(&settings, environment)
}

#[rstest]
#[case::missing_identity(false, 422, "invalid_request_error")]
#[case::rejected(true, 403, "permission_error")]
#[tokio::test]
async fn oidc_delete_errors(#[case] identity: bool, #[case] status: u16, #[case] kind: &str) {
    let (base, deletes, _files) = upstream(StatusCode::OK, OK).await;
    let (host, exchanges, _tokens) = upstream(StatusCode::FORBIDDEN, "exchange denied").await;
    let app = router(
        configured(&base, &host, identity),
        Router::new(),
        Router::new(),
    );
    let response = app.oneshot(delete("/files/f?model=m")).await.unwrap();
    let (code, body) = answer_of(response).await;
    assert_eq!(code.as_u16(), status, "{body}");
    assert_eq!(body.pointer("/error/code").unwrap(), &status.to_string());
    assert_eq!(body.pointer("/error/type").unwrap(), kind);
    assert!(body.pointer("/error/param").unwrap().is_null());
    assert!(seen_lines(&deletes).is_empty());
    assert_eq!(seen_lines(&exchanges).len(), usize::from(identity));
}

#[derive(Default)]
struct Seconds(AtomicU32);

impl GrantClock for Seconds {
    fn now_unix_seconds(&self) -> i64 {
        i64::from(self.0.load(Ordering::Relaxed))
    }
}

impl Clock for Seconds {
    fn now_unix_seconds(&self) -> f64 {
        f64::from(self.0.load(Ordering::Relaxed))
    }
}

async fn delete_again(app: &Router) {
    let mut request = delete("/files/f?model=m");
    request.extensions_mut().insert(caller_through_key_stage(
        r#"{"user_role":"proxy_admin","api_key":"sk-test"}"#,
    ));
    let response = app.clone().oneshot(request).await.unwrap();
    let (status, body) = answer_of(response).await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn oidc_reuse_until_expiry() {
    let (base, deletes, _files) = upstream(StatusCode::OK, OK).await;
    let issued = r#"{"access_token":"issued","expires_in":60}"#;
    let (host, exchanges, _tokens) = upstream(StatusCode::OK, issued).await;
    let server = configured(&base, &host, true);
    let clock = Arc::new(Seconds::default());
    let grants = Grants::new(
        &server,
        Arc::new(AzureHttp {
            runtime: Handle::current(),
            client: server.shared.client.clone(),
        }),
        Arc::<Seconds>::clone(&clock),
    );
    let app = routes(DeleteState {
        azure: OnceCell::from(grants.unwrap()),
        step: pre_call_step(&server),
        server,
    });
    delete_again(&app).await;
    clock.0.store(59, Ordering::Relaxed);
    delete_again(&app).await;
    assert_eq!(
        seen_lines(&exchanges),
        ["POST /v1/tenant/oauth2/v2.0/token "]
    );
    clock.0.store(61, Ordering::Relaxed);
    delete_again(&app).await;
    assert_eq!(seen_lines(&exchanges).len(), 2);
    assert_eq!(
        seen_lines(&deletes),
        ["DELETE /openai/files/f Bearer issued"; 3]
    );
}

#[tokio::test]
async fn invalid_azure_grant() {
    let (base, deletes, _files) = upstream(StatusCode::OK, OK).await;
    let settings = deployment("m", "d", base.trim_end_matches("/v1"))
        .replace(
            "openai/gpt-4o",
            "azure/gpt-4o\n      api_version: '2024-02-01'",
        )
        .replace(
            "api_key: sk-batch-read",
            "client_id: app\n      tenant_id: invalid/tenant\n      client_secret: confidential",
        );
    let server = gateway_in(&settings, BTreeMap::new());
    let app = router(server, Router::new(), Router::new());
    let response = app.oneshot(delete("/files/f?model=m")).await.unwrap();
    let (status, body) = answer_of(response).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    let message = body.pointer("/error/message").unwrap().as_str().unwrap();
    assert!(message.contains("Invalid tenant ID"), "{message}");
    assert!(!message.contains("confidential"));
    assert!(seen_lines(&deletes).is_empty());
}
