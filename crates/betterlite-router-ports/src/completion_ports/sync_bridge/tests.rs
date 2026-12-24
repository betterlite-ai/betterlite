#![cfg(test)]

use std::future::Future;
use std::pin::Pin;

use betterlite_models::decisions::Json;
use betterlite_sdk::router_completion::types::{RouterError, SyncAnswer, SyncBridge as _};
use tokio::runtime::{Builder, Handle};
use tokio::task::block_in_place;

use super::ThreadBridge;

type Settling = Pin<Box<dyn Future<Output = Result<SyncAnswer, RouterError>> + Send>>;

fn settled(bridge: &ThreadBridge) -> Json {
    let future: Settling = Box::pin(async {
        // Handle::current panics unless the bridge runs the future inside its runtime
        let _inside = Handle::current();
        Ok(SyncAnswer::Response(Box::new(Json::Bool(true))))
    });
    match bridge.block_on(future).unwrap() {
        SyncAnswer::Response(body) => *body,
        SyncAnswer::Stream(_) => panic!("the future answers with a response"),
    }
}

#[test]
fn settles_on_a_plain_thread() {
    let runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();
    let bridge = ThreadBridge {
        runtime: runtime.handle().clone(),
    };
    assert_eq!(settled(&bridge), Json::Bool(true));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settles_in_blocking_section() {
    let bridge = ThreadBridge {
        runtime: Handle::current(),
    };
    assert_eq!(block_in_place(|| settled(&bridge)), Json::Bool(true));
}

#[test]
fn panic_becomes_an_error() {
    let runtime = Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .unwrap();
    let bridge = ThreadBridge {
        runtime: runtime.handle().clone(),
    };
    let future: Settling = Box::pin(async { panic!("the fallback run broke") });
    let Err(error) = bridge.block_on(future) else {
        panic!("a panic never settles as an answer");
    };
    assert_eq!(error.to_string(), "the blocking fallback run panicked");
}
