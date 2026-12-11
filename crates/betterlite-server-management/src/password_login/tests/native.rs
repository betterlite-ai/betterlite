#![cfg(test)]

use crate::password_login::maintenance::LoginBreachCheck;
use crate::password_policy::breach::BreachChecker;
use axum::Router;
use axum::routing::get;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use secrecy::SecretString;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::task::JoinSet;

#[tokio::test]
async fn production_breach_adapter() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/range", listener.local_addr().unwrap());
    let app = Router::new().route(
        "/range/5BAA6",
        get(|| async { "1E4C9B93F3F0682250B6CF8331B7EE68FD8:1" }),
    );
    let mut tasks = JoinSet::new();
    tasks.spawn(async move { axum::serve(listener, app).await.unwrap() });
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let mut checker = BreachChecker {
        client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
        base,
        timeout: Duration::from_secs(5),
        enabled: true,
    };
    let password = SecretString::from("password");
    assert!(LoginBreachCheck::enabled(&checker));
    assert!(LoginBreachCheck::is_breached(&checker, &password).await);
    checker.enabled = false;
    assert!(!LoginBreachCheck::enabled(&checker));
    assert!(!LoginBreachCheck::is_breached(&checker, &password).await);
    tasks.shutdown().await;
}
