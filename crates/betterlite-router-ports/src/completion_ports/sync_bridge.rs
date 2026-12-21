use std::future::Future;
use std::pin::Pin;
use std::thread;

use betterlite_sdk::router_completion::types::{RouterError, SyncAnswer, SyncBridge};
use tokio::runtime::Handle;

// The sdk's SyncBridge over the runtime the router runs on.
pub struct ThreadBridge {
    pub runtime: Handle,
}

impl SyncBridge for ThreadBridge {
    fn block_on(
        &self,
        future: Pin<Box<dyn Future<Output = Result<SyncAnswer, RouterError>> + Send + '_>>,
    ) -> Result<SyncAnswer, RouterError> {
        // Handle::block_on panics on a thread the runtime drives, so the future always settles on a scoped thread of its own
        thread::scope(|scope| {
            scope
                .spawn(move || self.runtime.block_on(future))
                .join()
                .unwrap_or_else(|_panicked| {
                    Err(RouterError::from("the blocking fallback run panicked"))
                })
        })
    }
}

mod tests;
