use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use betterlite_http::error::HttpError;
use futures_util::StreamExt as _;

use super::super::relay::relay_upstream_bytes;
use super::support::{bytes, chunks, flagged_chunks};

fn open_flag() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

#[tokio::test]
async fn relay_upstream_bytes_passes_every_chunk_through() {
    let relayed = relay_upstream_bytes(chunks(vec![
        Ok(bytes("a")),
        Ok(bytes("b")),
        Err(HttpError::Timeout),
    ]));
    let items: Vec<Result<Vec<u8>, HttpError>> = relayed.collect().await;
    assert_eq!(items.len(), 3);
    assert_eq!(items[0].as_ref().unwrap(), &bytes("a"));
    assert_eq!(items[1].as_ref().unwrap(), &bytes("b"));
    assert!(matches!(items[2], Err(HttpError::Timeout)));
}

#[tokio::test]
async fn relay_upstream_bytes_closes_the_upstream_after_a_failed_chunk() {
    let flag = open_flag();
    let upstream = flagged_chunks(
        Arc::clone(&flag),
        vec![Ok(bytes("a")), Err(HttpError::Timeout), Ok(bytes("never"))],
    );
    let items: Vec<Result<Vec<u8>, HttpError>> = relay_upstream_bytes(upstream).collect().await;
    assert_eq!(items.len(), 2);
    assert!(matches!(items[1], Err(HttpError::Timeout)));
    assert!(flag.load(Ordering::SeqCst));
}

#[tokio::test]
async fn relay_upstream_bytes_closes_the_upstream_after_it_ends() {
    let flag = open_flag();
    let upstream = flagged_chunks(Arc::clone(&flag), vec![Ok(bytes("a"))]);
    let items: Vec<Result<Vec<u8>, HttpError>> = relay_upstream_bytes(upstream).collect().await;
    assert_eq!(items.len(), 1);
    assert!(flag.load(Ordering::SeqCst));
}

#[tokio::test]
async fn relay_upstream_bytes_keeps_the_upstream_open_until_the_relay_is_dropped() {
    let flag = open_flag();
    let upstream = flagged_chunks(Arc::clone(&flag), vec![Ok(bytes("a")), Ok(bytes("b"))]);
    let mut relayed = relay_upstream_bytes(upstream);
    let first = relayed.next().await.unwrap();
    assert_eq!(first.unwrap(), bytes("a"));
    assert!(!flag.load(Ordering::SeqCst));
    drop(relayed);
    assert!(flag.load(Ordering::SeqCst));
}
