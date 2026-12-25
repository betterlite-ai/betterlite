use rstest::rstest;

use super::support::{Setup, exception, harness, object};
use crate::api::realtime_websocket_route::SessionEnd;
use crate::pre_call::failure::PreCallFailure;

const GUARDRAIL_EVENT: &str =
    r#"{"type": "error", "error": {"type": "guardrail_error", "message": "blocked"}}"#;
const NAMED: &str = r#"{"model":"realtime-a","query_params":{"model":"realtime-a"},"guardrails":["first","second"]}"#;

// a failed pre-call sends guardrail_error with the exception's text, closes 1011 and frees both resources under its call id
#[tokio::test]
async fn precall_guardrail_1011_sends_the_error_and_closes() {
    let route = harness(Setup {
        denial: None,
        failure: Some(PreCallFailure::Proxy(Box::new(exception("blocked")))),
        end: SessionEnd::default(),
    });
    route
        .handshake(
            "/v1/realtime?model=realtime-a&guardrails=%20first,%20,second%20",
            &[],
        )
        .await;
    let entries = route.entries();
    assert_eq!(entries[2], "pre_call");
    assert_eq!(
        object(entries[3].strip_prefix("send ").unwrap()),
        object(GUARDRAIL_EVENT)
    );
    assert_eq!(
        entries[4..],
        [
            "close 1011 Pre-call error",
            "release budget",
            "release parallel call-1",
        ]
    );
    assert_eq!(route.pre_calls()[0].data, object(NAMED));
    assert!(route.sessions().is_empty());
}

// an empty guardrails value leaves the key out, while one of only commas and spaces is an empty list
#[rstest]
#[case::empty(
    "/v1/realtime?model=realtime-a&guardrails=",
    r#"{"model":"realtime-a","query_params":{"model":"realtime-a"}}"#
)]
#[case::blank(
    "/v1/realtime?model=realtime-a&guardrails=%20,%20",
    r#"{"model":"realtime-a","query_params":{"model":"realtime-a"},"guardrails":[]}"#
)]
#[tokio::test]
async fn precall_guardrail_1011_names_reach_the_pre_call_data(
    #[case] path: &str,
    #[case] data: &str,
) {
    let route = harness(Setup::default());
    route.handshake(path, &[]).await;
    assert_eq!(route.pre_calls()[0].data, object(data));
}
