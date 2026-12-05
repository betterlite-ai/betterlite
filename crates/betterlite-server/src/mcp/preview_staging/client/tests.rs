#![cfg(test)]

mod native;

use super::{PreviewClient, list_tools_within};
use betterlite_mcp::tools::schemas::McpTool;
use std::future::{Future, pending, ready};
use std::io;
use std::time::Duration;
use tokio::time::sleep;

struct Client {
    fail: bool,
    delay: Duration,
}
impl PreviewClient for Client {
    type Error = io::Error;
    fn timeout(&self) -> Option<Duration> {
        Some(self.delay)
    }
    fn connect(&mut self) -> impl Future<Output = Result<(), Self::Error>> {
        ready(Ok(()))
    }
    async fn list_tools(&mut self, _listing: Duration) -> Result<Vec<McpTool>, Self::Error> {
        sleep(self.delay).await;
        if self.fail {
            Err(io::Error::other("test-list-failure"))
        } else {
            Ok(Vec::new())
        }
    }
}

#[tokio::test(start_paused = true)]
async fn bounded_listing() {
    let mut client = Client {
        fail: false,
        delay: Duration::from_secs(2),
    };
    assert_eq!(
        list_tools_within(&mut client, Duration::from_secs(3), Duration::from_secs(30))
            .await
            .unwrap(),
        Some(Vec::new())
    );
    assert_eq!(
        list_tools_within(&mut client, Duration::from_secs(1), Duration::from_secs(30))
            .await
            .unwrap(),
        None
    );
}

#[tokio::test(start_paused = true)]
async fn preserves_list_error() {
    let mut client = Client {
        fail: true,
        delay: Duration::ZERO,
    };
    let error = list_tools_within(&mut client, Duration::from_secs(1), Duration::from_secs(30))
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "test-list-failure");
}

struct Pending<'flag>(&'flag mut bool);
struct DropMark<'flag>(&'flag mut bool);
impl Drop for DropMark<'_> {
    fn drop(&mut self) {
        *self.0 = true;
    }
}
impl PreviewClient for Pending<'_> {
    type Error = io::Error;
    fn timeout(&self) -> Option<Duration> {
        None
    }
    fn connect(&mut self) -> impl Future<Output = Result<(), Self::Error>> {
        ready(Ok(()))
    }
    async fn list_tools(&mut self, _listing: Duration) -> Result<Vec<McpTool>, Self::Error> {
        let _mark = DropMark(self.0);
        pending().await
    }
}

#[tokio::test(start_paused = true)]
async fn deadline_cancels_the_call() {
    let mut dropped = false;
    {
        let mut client = Pending(&mut dropped);
        assert_eq!(
            list_tools_within(
                &mut client,
                Duration::from_millis(100),
                Duration::from_secs(30)
            )
            .await
            .unwrap(),
            None
        )
    };
    assert!(dropped);
}
