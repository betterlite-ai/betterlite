use betterlite_core::api::realtime_websocket_route::session_end::SessionLogged;
use rstest::rstest;

use super::support::{Setup, harness, object};
use crate::api::realtime_websocket_route::{SessionEnd, SessionFailure};

// a refused upstream handshake sends server_error with the status, closes with its mapped code, and finally frees only the budget
#[rstest]
#[case::unauthorized(401, 1008)]
#[case::forbidden(403, 1008)]
#[case::rate_limited(429, 1013)]
#[case::unavailable(503, 1011)]
#[tokio::test]
async fn upstream_handshake_refusal_maps_the_status(#[case] status: u16, #[case] code: u16) {
    let route = harness(Setup {
        denial: None,
        failure: None,
        end: SessionEnd {
            logged: SessionLogged {
                success: false,
                failure: true,
            },
            failure: Some(SessionFailure::HandshakeRefused {
                status_code: status,
            }),
        },
    });
    route.handshake("/v1/realtime?model=realtime-a", &[]).await;
    let entries = route.entries();
    let message = format!("Upstream realtime handshake rejected with HTTP {status}");
    let event =
        format!(r#"{{"type":"error","error":{{"type":"server_error","message":"{message}"}}}}"#);
    assert_eq!(
        object(entries[5].strip_prefix("send ").unwrap()),
        object(&event)
    );
    assert_eq!(
        entries[6..],
        [
            format!("close {code} {message}"),
            "release budget".to_owned()
        ]
    );
}
