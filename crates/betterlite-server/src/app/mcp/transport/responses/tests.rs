#![cfg(test)]

use super::AppStream;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::responses_stream_driver::source::{PayloadSource as _, PrefetchedSource};

#[tokio::test]
async fn discovery_event_limit() {
    let mut payload = br#"{"type":"response.output_item.added","sequence_number":1,"output_index":0,"item":{"id":"msg_a","type":"message","role":"assistant","status":"in_progress","content":[]}}"#.to_vec();
    let limit = ApiLimits::default().max_event_bytes;
    payload.resize(limit, b' ');
    let mut oversized = payload.clone();
    oversized.push(b' ');
    let source = PrefetchedSource::new(vec![Ok(oversized.clone()), Ok(payload.clone())]);
    let mut stream = AppStream {
        opened: false,
        events: Vec::new().into_iter(),
        source: Box::new(source),
    };
    assert_eq!(stream.next_payload().await.unwrap().unwrap(), oversized);
    assert!(!stream.opened);
    assert_eq!(stream.next_payload().await.unwrap().unwrap(), payload);
    assert!(stream.opened);
}
