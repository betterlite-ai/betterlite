#![cfg(test)]
use super::*;

#[tokio::test]
async fn keeps_stream_metadata_and_finishes_a_partial_frame() {
    let mut hidden = Object::new();
    hidden.insert(
        "request_id".to_owned(),
        super::super::convert("hello").unwrap(),
    );
    let response = http::Response::new(Body::from("data: first\n\ndata: second"));
    let mut events = Events {
        response: Response::from(response),
        parser: SseParser::default(),
        pending: VecDeque::new(),
        hidden: hidden.clone(),
    };
    assert_eq!(events.hidden_params(), &hidden);
    assert_eq!(events.next_event().await.unwrap().unwrap(), b"first");
    assert_eq!(events.next_event().await.unwrap().unwrap(), b"second");
    assert!(events.next_event().await.is_none());
}
