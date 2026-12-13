#![cfg(test)]
use super::*;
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
    let decoded: Json = serde_json::from_slice(&event).unwrap();
    let Json::Object(body) = decoded else {
        panic!("the restated event is a JSON object");
    };
    let Some(Json::Object(response)) = body.get("response") else {
        panic!("the restated event carries a response object");
    };
    let Some(Json::Object(usage)) = response.get("usage") else {
        panic!("the restated response carries usage");
    };
    assert_eq!(
        usage.get("cost"),
        Some(&serde_json::from_str::<Json>("0.5").unwrap())
    );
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
    let decoded: Json = serde_json::from_slice(&event).unwrap();
    let Json::Object(body) = decoded else {
        panic!("the created event is a JSON object");
    };
    let Some(Json::Object(response)) = body.get("response") else {
        panic!("the created event carries a response object");
    };
    let Some(Json::Object(usage)) = response.get("usage") else {
        panic!("the created response carries usage");
    };
    assert!(usage.get("cost").is_none());
    assert_eq!(
        usage.get("cost_in_usd_ticks"),
        Some(&serde_json::from_str::<Json>("5000000000").unwrap())
    );
}
