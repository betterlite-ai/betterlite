#![cfg(test)]
use super::*;
use futures_util::StreamExt as _;
use futures_util::stream;

#[tokio::test]
async fn keeps_stream_metadata_and_finishes_a_partial_frame() {
    let mut hidden = Object::new();
    hidden.insert(
        "request_id".to_owned(),
        super::super::convert("hello").unwrap(),
    );
    let mut events = Events {
        body: stream::iter([Ok::<_, HttpError>(b"data: first\n\ndata: second".to_vec())]).boxed(),
        parser: SseParser::default(),
        pending: VecDeque::new(),
        hidden: hidden.clone(),
        xai: false,
    };
    assert_eq!(events.hidden_params(), &hidden);
    assert_eq!(events.next_event().await.unwrap().unwrap(), b"first");
    assert_eq!(events.next_event().await.unwrap().unwrap(), b"second");
    assert!(events.next_event().await.is_none());
}

#[tokio::test]
async fn search_stream_restates_terminal_cost_ticks() {
    let wire = "data: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp-1\",\"created_at\":7,\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":2,\"total_tokens\":3,\"cost_in_usd_ticks\":5000000000}}}\n\n";
    let mut events = Events {
        body: stream::iter([Ok::<_, HttpError>(wire.as_bytes().to_vec())]).boxed(),
        parser: SseParser::default(),
        pending: VecDeque::new(),
        hidden: Object::new(),
        xai: true,
    };
    let event = events.next_event().await.unwrap().unwrap();
    let fields: serde_json::Value = serde_json::from_slice(&event).unwrap();
    assert_eq!(fields["response"]["usage"]["cost"], 0.5_f64);
}

// a created event carries the same ticks as a terminal one, so only the terminal three turn them into a cost
#[tokio::test]
async fn leaves_non_terminal_events_unrestated() {
    let wire = "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp-1\",\"created_at\":7,\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":2,\"total_tokens\":3,\"cost_in_usd_ticks\":5000000000}}}\n\n";
    let mut events = Events {
        body: stream::iter([Ok::<_, HttpError>(wire.as_bytes().to_vec())]).boxed(),
        parser: SseParser::default(),
        pending: VecDeque::new(),
        hidden: Object::new(),
        xai: true,
    };
    let event = events.next_event().await.unwrap().unwrap();
    let fields: serde_json::Value = serde_json::from_slice(&event).unwrap();
    assert!(fields["response"]["usage"].get("cost").is_none());
    assert_eq!(
        fields["response"]["usage"]["cost_in_usd_ticks"],
        5_000_000_000_i64
    );
}
