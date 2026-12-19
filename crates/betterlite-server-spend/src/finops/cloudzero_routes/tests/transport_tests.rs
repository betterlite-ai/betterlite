#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::finops::cloudzero::delivery::payload::BillingDrop;
use betterlite_logging::finops::cloudzero::delivery::transport::{
    BillingDropRequest, BillingTransport, Clock,
};
use chrono::Utc;
use secrecy::SecretString;

use super::transport::{BillingPostError, ProxiedBillingTransport, SystemClock};

#[test]
fn system_clock_reads_the_current_time() {
    let before = Utc::now();
    let now = Clock::now(&SystemClock);
    let elapsed = now.signed_duration_since(before);
    assert!(
        elapsed.num_seconds().abs() <= 5,
        "SystemClock::now is within five seconds of Utc::now"
    );
}

#[tokio::test]
async fn proxied_transport_rejects_an_invalid_url() {
    let environment = BTreeMap::new();
    let trust = ProxyTrust::default();
    let policy = Arc::new(ProxyPolicy::resolve(&trust, &environment).expect("a proxy policy"));
    let client = ProxiedClient::outbound(&policy).expect("a proxied client");
    let transport = ProxiedBillingTransport {
        client: Arc::new(client),
    };
    let body = BillingDrop {
        month: String::from("2026-01"),
        operation: "replace_hourly",
        data: Vec::new(),
    };
    let request = BillingDropRequest {
        url: SecretString::from(String::from("not a url")),
        authorization: SecretString::from(String::from("Bearer b3076")),
        timeout: Duration::from_secs(1),
        body: &body,
    };
    let error = BillingTransport::post(&transport, &request)
        .await
        .expect_err("a URL error");
    assert!(matches!(error, BillingPostError::Url(_)));
}
