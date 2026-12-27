use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_a2a::watsonx_credentials::bearer::TokenClock;
use tokio::time::Instant;

// LiteLLM's watsonx token cache reads time.monotonic() for expiry and time.time() for a CP4D expiration
#[derive(Clone, Copy)]
pub struct A2aClock {
    pub started: Instant,
}

impl TokenClock for A2aClock {
    fn monotonic(&self) -> Duration {
        self.started.elapsed()
    }

    fn unix_seconds(&self) -> i64 {
        let elapsed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        i64::try_from(elapsed).unwrap_or(i64::MAX)
    }
}
