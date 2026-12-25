pub mod error;
pub mod key;
pub mod lifecycle;
pub mod load;
pub mod service;
pub mod store;

pub mod flush;
mod tests;

use std::time::Duration;

// _ADAPTIVE_ROUTER_FLUSH_INTERVAL_SECONDS: a fixed 10-second drain, never overridden by config or env
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(10);

// LiteLLM's dicts are unbounded; an existing key coalesces, and a new key at the cap flushes once and is dropped
pub const MAX_AGGREGATED_KEYS: usize = 1024;
