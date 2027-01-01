use std::str::from_utf8;

use axum::body::BodyDataStream;
use axum::http::StatusCode;
use futures_util::StreamExt as _;
use rust_decimal::Decimal;
use serde::Deserialize;

use super::{App, Charge, Scenario};

const SSE: &str = "text/event-stream";
const PARTIAL: &str = concat!(
    r#"data: {"id":"chatcmpl-part","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o-mini","choices":[{"index":0,"delta":{"role":"assistant","content":"Hi"},"finish_reason":null}]}"#,
    "\r\n\r\n",
    r#"data: {"id":"chatcmpl-part","object":"chat.completion.chunk","created":1700000000,"model":"gpt-4o-mini","choices":[],"usage":{"prompt_tokens":1000,"completion_tokens":100,"total_tokens":1100}}"#,
    "\r\n\r\n"
);

async fn read_at_least(stream: &mut BodyDataStream, length: usize) -> Vec<u8> {
    let mut received = Vec::new();
    while received.len() < length {
        let bytes = stream.next().await.unwrap().unwrap();
        received.extend_from_slice(&bytes);
    }
    received
}

pub(super) async fn disconnect(app: &mut App) {
    let sending = app.upstream.delayed(SSE);
    sending.try_send(PARTIAL).unwrap();
    let input =
        r#"{"model":"gpt-4o-mini","messages":[{"role":"user","content":"Hello"}],"stream":true}"#;
    let response = app.post("/openai/v1/chat/completions", input).await;
    assert_eq!(response.status(), StatusCode::OK);
    let request = app.upstream.requests.try_recv().unwrap();
    assert_eq!(request.host, "api.openai.com");
    let mut stream = response.into_body().into_data_stream();
    let partial = read_at_least(&mut stream, PARTIAL.len()).await;
    assert_eq!(partial, PARTIAL.as_bytes());
    assert!(app.recorder.successes.lock().unwrap().is_empty());
    // The upstream is still open, with neither a finish reason nor [DONE].
    app.upstream.expect_disconnect = true;
    drop(stream);
    drop(sending);
    app.shutdown(&[Charge {
        prompt: 1000,
        completion: 100,
        total: 1100,
        cost: Decimal::new(21, 5),
    }])
    .await;
}

const COMMENT: &str = ": keep-alive\r\n\r\n";
const START: &str = concat!(
    ": keep-alive\r\n\r\nevent: message_delta\r\n",
    r#"data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":1000,"out"#
);
const END: &str = "put_tokens\":100}}\r\n\r\n";
const STOP: &str = "data: {\"type\":\"message_stop\"}\r\n\r\n";

#[derive(Deserialize)]
struct MessageDelta {
    usage: Usage,
}

#[derive(Deserialize)]
struct Usage {
    input_tokens: u64,
    output_tokens: u64,
    #[serde(with = "rust_decimal::serde::arbitrary_precision")]
    cost: Decimal,
}

fn injected(bytes: &[u8]) {
    let text = from_utf8(bytes).unwrap();
    let json = text
        .strip_prefix(COMMENT)
        .unwrap()
        .strip_prefix("event: message_delta\r\ndata: ")
        .unwrap()
        .strip_suffix(STOP)
        .unwrap()
        .strip_suffix("\r\n\r\n")
        .unwrap();
    let delta: MessageDelta = serde_json::from_str(json).unwrap();
    assert_eq!(delta.usage.input_tokens, 1000);
    assert_eq!(delta.usage.output_tokens, 100);
    assert_eq!(delta.usage.cost, Decimal::new(45, 4));
}

pub(super) async fn configured(app: &mut App, scenario: Scenario) {
    let request = if matches!(scenario, Scenario::Unpriceable) {
        r#"{"model":"oracle-unlisted-model","stream":true}"#
    } else {
        r#"{"model":"claude-sonnet-4-5-20250929","stream":true}"#
    };
    let sending = app.upstream.delayed(SSE);
    sending.try_send(START).unwrap();
    let response = app.post("/oracle-cost", request).await;
    assert_eq!(response.status(), StatusCode::OK);
    let sent = app.upstream.requests.try_recv().unwrap();
    assert_eq!(sent.host, "cost.test");
    assert!(sent.path.ends_with(":streamRawPredict"));
    let mut stream = response.into_body().into_data_stream();
    // Require a frame to reach the client before releasing the second half of the usage line.
    let mut received = read_at_least(&mut stream, COMMENT.len()).await;
    if matches!(scenario, Scenario::Inject) {
        assert_eq!(received, COMMENT.as_bytes());
    }
    sending.try_send(END).unwrap();
    sending.try_send(STOP).unwrap();
    drop(sending);
    while let Some(chunk) = stream.next().await {
        received.extend_from_slice(&chunk.unwrap());
    }
    if matches!(scenario, Scenario::Inject) {
        injected(&received);
    } else {
        assert_eq!(received, format!("{START}{END}{STOP}").as_bytes());
    }
    app.drain().await;
}
