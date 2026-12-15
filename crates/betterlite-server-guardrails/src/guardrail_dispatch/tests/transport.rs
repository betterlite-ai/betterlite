use std::sync::Mutex;
use std::time::Duration;

use betterlite_config::tls::Verification;
use betterlite_guardrails::vigil_guard::transient::TransportError;

use super::super::vigil::VigilPost;
use super::ports;

#[tokio::test]
async fn live_vigil_custom_trust_is_required_for_timeout_clients() {
    let settings = ports();
    let mut tls = settings.tls;
    let path = "nonexistent-vigil-ca.pem".to_owned();
    tls.verification = Verification::CaFile(path.clone());
    tls.ca_file = Some(path);
    let post = VigilPost {
        base: settings.client,
        tls,
        cached: Mutex::new(None),
    };
    let default = post.base.limits.connect_timeout;
    let original = post.client(default).await.unwrap();
    assert_eq!(original.limits.connect_timeout, default);
    let error = post.client(Duration::from_secs(5)).await.unwrap_err();
    assert_eq!(error, TransportError::Other);
}

#[tokio::test]
async fn live_vigil_timeout_client_drains_with_injected_client() {
    let settings = ports();
    let mut post = VigilPost {
        base: settings.client,
        tls: settings.tls,
        cached: Mutex::new(None),
    };
    post.base.network_mock = true;
    let connect = Duration::from_secs(5);
    let client = post.client(connect).await.unwrap();
    assert!(client.network_mock);
    assert_eq!(client.limits.connect_timeout, connect);
    let token = client.tracker.token();
    assert_eq!(post.base.tracker.len(), 1);
    drop(token);
    post.base.drain(Duration::from_secs(1)).await.unwrap();
    assert!(client.tracker.is_closed());
    post.tls.ca_file = Some("unreadable-after-first-use.pem".to_owned());
    let cached = post.client(connect).await.unwrap();
    assert!(cached.tracker.is_closed());
    assert_eq!(cached.limits.connect_timeout, connect);
    post.tls.ca_file = None;
    let other = post.client(Duration::from_secs(2)).await.unwrap();
    assert_eq!(other.limits.connect_timeout, Duration::from_secs(2));
}
