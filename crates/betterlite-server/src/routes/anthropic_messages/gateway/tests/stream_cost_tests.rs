use std::time::Duration;

use super::{GatewayMessagesDispatch, STREAM, clock, load, no_interceptors, object, state_for};
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::stream_chunks::StreamItem;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use futures_util::StreamExt as _;
use rstest::rstest;

#[rstest]
#[case::priced("claude-haiku-4-5-20251001", "")]
#[case::unpriced("claude-oracle-unpriced-1", "")]
#[case::mixed_group(
    "claude-oracle-unpriced-1",
    "  - model_name: messages-test\n    litellm_params:\n      model: anthropic/claude-haiku-4-5-20251001\n      api_key: oracle-key\n    model_info:\n      id: priced-neighbor\n"
)]
#[tokio::test]
async fn stream_cost_is_not_invented(#[case] model: &str, #[case] neighbor: &str) {
    let events = STREAM.replace("claude-3-haiku-20240307", model);
    let upstream = serve(
        reply("200 OK", &[("content-type", "text/event-stream")], &events),
        Duration::ZERO,
    )
    .unwrap();
    let api_base = format!("http://{}", upstream.address);
    let config = load(&format!(
        "model_list:\n  - model_name: messages-test\n    litellm_params:\n      model: anthropic/{model}\n      api_base: {api_base}\n      api_key: oracle-key\n    model_info:\n      id: selected\n{neighbor}"
    ));
    let state = state_for(&config);
    let dispatch = GatewayMessagesDispatch::new(&state, no_interceptors(), clock());
    let data = object(&format!(
        r#"{{"model":"anthropic/{model}","max_tokens":16,"messages":[{{"role":"user","content":"hello"}}],"stream":true,"api_base":"{api_base}","api_key":"oracle-key","litellm_metadata":{{"model_info":{{"id":"selected"}}}}}}"#
    ));
    let MessagesOutcome::Stream { mut source, hidden } =
        dispatch.dispatch(data, None).await.unwrap()
    else {
        panic!("the call did not stream");
    };
    assert!(!hidden.contains_key("response_cost"));
    let mut received = Vec::new();
    while let Some(item) = source.items.next().await {
        let StreamItem::Bytes(bytes) = item.unwrap() else {
            panic!("the native stream did not yield bytes");
        };
        received.extend_from_slice(&bytes);
    }
    assert_eq!(received, events.as_bytes());
    assert!(upstream.finish().unwrap().body.contains(model));
}
