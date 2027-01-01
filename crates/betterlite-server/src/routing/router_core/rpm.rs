use std::sync::Arc;

use betterlite_config::types::RoutingStrategy;
use betterlite_router::router_observations::counter::CounterSink;
use betterlite_router::static_eligibility::rpm::{RpmCounts, RpmUsage};
use betterlite_router::usage_routing::window::{UsageWindows, window_keys};
use chrono::{DateTime, Utc};

mod tests;
pub mod windows;

pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

// What _pre_call_checks' RPM CHECK reads: the router's local counter and the group's usage window, unless the strategy skips the check.
pub struct RpmReads {
    skipped: bool,
    counters: Option<Arc<dyn CounterSink>>,
    // the router cache's usage windows, which the usage-based strategy reads too
    pub(super) windows: Option<Arc<dyn UsageWindows + Send + Sync>>,
    clock: Clock,
}

impl RpmReads {
    // the whole check sits under `routing_strategy != "usage-based-routing-v2"`
    #[must_use]
    pub fn new(strategy: RoutingStrategy) -> Self {
        Self {
            skipped: matches!(strategy, RoutingStrategy::UsageBasedRoutingV2),
            counters: None,
            windows: None,
            clock: Arc::new(Utc::now),
        }
    }

    #[must_use]
    pub fn with_counters(mut self, counters: Arc<dyn CounterSink>) -> Self {
        self.counters = Some(counters);
        self
    }

    #[must_use]
    pub fn with_windows(mut self, windows: Arc<dyn UsageWindows + Send + Sync>) -> Self {
        self.windows = Some(windows);
        self
    }

    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    // A missing counter or window reads as 0, as `cache.get_cache(...) or 0` and `.get(model_id, 0)` do; a failing window store reads cold.
    #[must_use]
    pub fn counts(&self, model_id: &str, group: &str) -> RpmUsage {
        if self.skipped {
            return RpmUsage::Skipped;
        }
        let local = self
            .counters
            .as_ref()
            .and_then(|counters| counters.read(model_id))
            .unwrap_or_default();
        let (_tokens, key) = window_keys(group, (self.clock)());
        let window = self
            .windows
            .as_ref()
            .and_then(|windows| windows.read(&key).ok().flatten())
            .and_then(|counts| counts.get(model_id).copied())
            .unwrap_or_default();
        RpmUsage::Counted(RpmCounts { local, window })
    }
}
