#![cfg(test)]

use super::super::{PATH, PROBE_PATH, router};
use super::fixtures::{Fixture, request};
use betterlite_secret_managers::secret_read_dispatch::http_transport::{
    DEFAULT_TIMEOUT, HttpMethod, MAX_RESPONSE_BYTES, TlsVerification,
};
use rstest::rstest;
use std::sync::atomic::Ordering;

#[rstest]
#[case::verified("true", TlsVerification::Enabled)]
#[case::unverified("false", TlsVerification::Disabled)]
#[tokio::test]
async fn active_client_auth_and_tls(#[case] verify: &str, #[case] expected: TlsVerification) {
    let mut fixture = Fixture::new();
    let app = router(fixture.state.clone());
    let body =
        format!(r#"{{"ssl_verify":"{verify}","client_cert":"cert.pem","client_key":"key.pem"}}"#);
    assert_eq!(request(&app, "POST", PATH, &body).await.0, 200);
    fixture
        .state
        .runtime
        .lock()
        .unwrap()
        .environment
        .boot
        .clear();
    fixture
        .state
        .runtime
        .lock()
        .unwrap()
        .environment
        .overlay
        .clear();
    fixture.state.database = None;
    let probe_app = router(fixture.state);
    let (status, reply) = request(&probe_app, "POST", PROBE_PATH, "").await;
    assert_eq!(status, 200);
    assert_eq!(
        reply["message"],
        "Successfully connected to CyberArk Conjur at https://conjur"
    );
    assert_eq!(reply["status"], "success");
    assert_eq!(request(&probe_app, "POST", PROBE_PATH, "").await.0, 200);
    let requests = fixture.exchange.calls.lock().unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].url,
        "https://conjur/authn/boot-account/boot-user/authenticate"
    );
    assert_eq!(requests[0].tls, expected);
    assert_eq!(
        requests[0].certificate.as_ref().unwrap().key_path,
        "key.pem"
    );
    assert_eq!(requests[1].url, "https://conjur/whoami");
    assert_eq!(requests[1].method, HttpMethod::Get);
    assert_eq!(requests[1].headers.len(), 1);
    assert_eq!(requests[1].headers[0].0, "authorization");
    assert_eq!(
        requests[1].headers[0].1.expose(),
        "Token token=\"eyJwcm90ZWN0ZWQiOiJhYmMifQ==\""
    );
    assert_eq!(requests[1].tls, expected);
    assert_eq!(requests[1].timeout, DEFAULT_TIMEOUT);
    assert_eq!(requests[1].max_response_bytes, MAX_RESPONSE_BYTES);
    assert!(!requests[1].follow_redirects);
    assert!(requests[1].body.is_none());
    assert!(requests[1].certificate.is_none());
    drop(requests);
}

#[rstest]
#[case::timeout(0, 502)]
#[case::below(199, 502)]
#[case::first(200, 200)]
#[case::last(299, 200)]
#[case::redirect(300, 502)]
#[case::denied(403, 502)]
#[tokio::test]
async fn whoami_status_boundaries(#[case] upstream: u16, #[case] expected: u16) {
    let fixture = Fixture::new();
    let app = router(fixture.state.clone());
    assert_eq!(request(&app, "POST", PATH, "{}").await.0, 200);
    assert_eq!(request(&app, "POST", PROBE_PATH, "").await.0, 200);
    fixture.exchange.status.store(upstream, Ordering::SeqCst);
    let (status, reply) = request(&app, "POST", PROBE_PATH, "").await;
    assert_eq!(status, expected);
    if expected == 502 {
        assert_eq!(reply["detail"], "CyberArk token validation failed");
    }
    assert_eq!(fixture.exchange.calls.lock().unwrap().len(), 3);
}

#[rstest]
#[case::denied(403)]
#[case::timeout(0)]
#[tokio::test]
async fn authentication_failure_stops_probe(#[case] upstream: u16) {
    let fixture = Fixture::new();
    let app = router(fixture.state.clone());
    assert_eq!(request(&app, "POST", PATH, "{}").await.0, 200);
    fixture
        .exchange
        .auth_status
        .store(upstream, Ordering::SeqCst);
    let (status, reply) = request(&app, "POST", PROBE_PATH, "").await;
    assert_eq!(status, 502);
    assert_eq!(reply["detail"], "CyberArk authentication failed");
    assert_eq!(fixture.exchange.calls.lock().unwrap().len(), 1);
}
