use axum::body::Bytes;
use rstest::rstest;

use super::support::{EVENT_STREAM, ReplacingHook, caller, delta_frame, holds, request};
use crate::passthrough_reply::dispatch::{
    event_stream_media, is_event_stream, rewrite_event_stream, stream_rewritable,
};
use crate::passthrough_reply::parts::HookMaps;

#[rstest]
#[case::bedrock_event_stream(Some("bedrock"), EVENT_STREAM, true)]
#[case::bedrock_with_parameters(
    Some("bedrock"),
    "application/vnd.amazon.eventstream; charset=binary",
    true
)]
#[case::bedrock_json(Some("bedrock"), "application/json", false)]
#[case::other_provider(Some("anthropic"), EVENT_STREAM, false)]
#[case::no_provider(None, EVENT_STREAM, false)]
fn dispatch_event_stream_detection(
    #[case] provider: Option<&str>,
    #[case] content_type: &str,
    #[case] expected: bool,
) {
    assert_eq!(is_event_stream(provider, content_type), expected);
}

#[rstest]
#[case::bedrock(Some("bedrock"), Some(EVENT_STREAM))]
#[case::other_provider(Some("openai"), None)]
#[case::no_provider(None, None)]
fn dispatch_event_stream_media_type(
    #[case] provider: Option<&str>,
    #[case] expected: Option<&str>,
) {
    assert_eq!(event_stream_media(provider), expected);
}

#[rstest]
#[case::converse_stream(Some("bedrock"), Some("/model/claude/converse-stream"), true)]
#[case::converse(Some("bedrock"), Some("/model/claude/converse"), true)]
#[case::invoke_stream(
    Some("bedrock"),
    Some("/model/claude/invoke-with-response-stream"),
    false
)]
#[case::missing_endpoint(Some("bedrock"), None, false)]
#[case::other_provider(Some("vertex_ai"), Some("/model/claude/converse-stream"), false)]
#[case::no_provider(None, Some("/model/claude/converse-stream"), false)]
fn dispatch_rewritable_endpoints(
    #[case] provider: Option<&str>,
    #[case] endpoint: Option<&str>,
    #[case] expected: bool,
) {
    assert_eq!(stream_rewritable(provider, endpoint), expected);
}

#[tokio::test]
async fn dispatch_bedrock_rewrite_runs_the_hook() {
    let hook = ReplacingHook::new("World");
    let maps = HookMaps::read(&request("bedrock", "/converse-stream"), &caller()).unwrap();
    let body = Bytes::from(delta_frame("Hello"));
    let rewritten = rewrite_event_stream(body, Some("bedrock"), &hook, &maps)
        .await
        .unwrap();
    assert_eq!(hook.calls(), 1);
    assert!(holds(&rewritten, "World"));
    assert!(!holds(&rewritten, "Hello"));
}

#[rstest]
#[case::other_provider(Some("openai"))]
#[case::no_provider(None)]
#[tokio::test]
async fn dispatch_other_providers_keep_their_bytes(#[case] provider: Option<&str>) {
    let hook = ReplacingHook::new("World");
    let maps = HookMaps::read(&request("openai", "/converse-stream"), &caller()).unwrap();
    let body = Bytes::from(delta_frame("Hello"));
    let rewritten = rewrite_event_stream(body.clone(), provider, &hook, &maps)
        .await
        .unwrap();
    assert_eq!(hook.calls(), 0);
    assert_eq!(rewritten, body);
}
