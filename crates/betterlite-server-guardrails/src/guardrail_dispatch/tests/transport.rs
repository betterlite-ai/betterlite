use std::sync::{Mutex, mpsc};
use std::time::Duration;

use betterlite_config::tls::Verification;
use betterlite_guardrails::vigil_guard::analysis::{AnalyzeMode, AnalyzePayload, Source};
use betterlite_guardrails::vigil_guard::handler_protocol::{AsyncPostHandler as _, RequestTimeout};
use betterlite_guardrails::vigil_guard::transient::TransportError;
use http::HeaderMap;
use indexmap::IndexMap;
use tokio::runtime::Builder;

use super::super::vigil::VigilPost;
use super::ports;

#[tokio::test]
async fn live_vigil_custom_trust_is_required_for_timeout_clients() {
    let settings = ports();
    let mut tls = settings.tls.clone();
    let path = "nonexistent-vigil-ca.pem".to_owned();
    tls.verification = Verification::CaFile(path.clone());
    tls.ca_file = Some(path);
    let mut post = VigilPost {
        base: settings.client,
        tls,
        cached: Mutex::new(None),
    };
    let default = post.base.limits.connect_timeout;
    let original = post.client(default).await.unwrap();
    assert_eq!(original.limits.connect_timeout, default);
    let error = post.client(Duration::from_secs(5)).await.unwrap_err();
    assert_eq!(error, TransportError::Other);
    post.tls = settings.tls;
    let retry = post.client(Duration::from_secs(5)).await.unwrap();
    assert_eq!(retry.limits.connect_timeout, Duration::from_secs(5));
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

#[test]
fn live_vigil_deadline_covers_shared_client_construction() {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let settings = ports();
        let post = VigilPost {
            base: settings.client,
            tls: settings.tls,
            cached: Mutex::new(None),
        };
        let (release, wait) = mpsc::sync_channel(1);
        let occupied = post
            .base
            .tracker
            .spawn_blocking(move || wait.recv_timeout(Duration::from_secs(5)));
        let payload = AnalyzePayload {
            text: "hello".to_owned(),
            source: Source::UserInput,
            mode: AnalyzeMode::Full,
            metadata: IndexMap::new(),
        };
        let deadline = RequestTimeout {
            total: Duration::from_millis(20),
            connect: Duration::from_secs(5),
        };
        let headers = HeaderMap::new();
        let request = || post.post("https://example.test/", &headers, &payload, deadline);
        let (first, second) = tokio::join!(request(), request());
        assert_eq!(first, Err(TransportError::Timeout));
        assert_eq!(second, Err(TransportError::Timeout));
        assert_eq!(post.base.tracker.len(), 2);
        release.send(()).unwrap();
        occupied.await.unwrap().unwrap();
        let built = post.client(deadline.connect).await.unwrap();
        assert_eq!(built.limits.connect_timeout, deadline.connect);
    });
}
