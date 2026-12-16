use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use betterlite_config::sections::rate_limiter_settings;
use betterlite_rate_limit::concurrency_gauges::ConcurrencyGauges;
use betterlite_rate_limit::fail_closed::FailClosedPolicy;
use betterlite_rate_limit::limiter_assembly::{CallTypeRateLimiter, RateLimiterAssembly};
use betterlite_rate_limit::limiter_records::LimiterClock;
use betterlite_rate_limit::post_call_settlement::batch_enqueued::BatchEnqueuedTokenStore;
use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use betterlite_rate_limit::rate_limit_window_store::WindowStore;
use betterlite_rate_limit::token_adjustments::store::TokenAdjustments;
use betterlite_rate_limit::windowed_admission::{SlotIdGenerator, WindowedAdmission};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::task::TaskTracker;

use crate::proxy_logging::adapters::limiter::testing_fakes::{FakeCache, NoBatchStore, NoPorts};

struct FixedClock;

impl LimiterClock for FixedClock {
    fn current_time(&self) -> SystemTime {
        UNIX_EPOCH
            .checked_add(Duration::from_secs(1_700_000_000))
            .unwrap_or(UNIX_EPOCH)
    }
}

#[derive(Default)]
struct UniqueSlotIds(AtomicU64);

impl SlotIdGenerator for UniqueSlotIds {
    fn next_slot_id(&self) -> String {
        format!("slot-{}", self.0.fetch_add(1, Ordering::SeqCst))
    }
}

pub(crate) struct FakeLimiter {
    pub(crate) hook: Arc<RateLimitPreCallHook>,
    pub(crate) batch_store: Arc<dyn BatchEnqueuedTokenStore>,
    #[cfg(test)]
    pub(crate) cache: Arc<FakeCache>,
}

fn fake_admission(
    cache: &Arc<FakeCache>,
    window_size: i64,
) -> (
    Arc<WindowStore>,
    Arc<ConcurrencyGauges>,
    Arc<WindowedAdmission>,
) {
    let windows = Arc::new(WindowStore {
        cache: Arc::<FakeCache>::clone(cache),
        rate_limiter_script: None,
        counter_read_script: None,
        request_batch: None,
        check_and_increment_lock: AsyncMutex::new(()),
    });
    let gauges = Arc::new(ConcurrencyGauges {
        cache: Arc::<FakeCache>::clone(cache),
        clock: Arc::new(FixedClock),
        acquire_script: None,
        release_script: None,
        count_script: None,
        release_batch: None,
        fail_closed: FailClosedPolicy::default(),
        check_and_increment_lock: AsyncMutex::new(()),
    });
    let admission = Arc::new(WindowedAdmission {
        window_size,
        clock: Arc::clone(&gauges.clock),
        fail_closed: gauges.fail_closed,
        windows: Arc::clone(&windows),
        refund_script: None,
        gauges: Arc::clone(&gauges),
        slot_ids: Arc::new(UniqueSlotIds::default()),
    });
    (windows, gauges, admission)
}

fn fake_assembly(cache: &Arc<FakeCache>) -> Arc<RateLimiterAssembly> {
    let settings = rate_limiter_settings::Settings::default();
    let (windows, gauges, admission) = fake_admission(cache, settings.window_size);
    let adjustments = Arc::new(TokenAdjustments {
        windows: Arc::clone(&windows),
        usage: Arc::<FakeCache>::clone(cache),
        post_call_batch: None,
        token_increment_script: None,
        guarded_token_script: None,
    });
    Arc::new(RateLimiterAssembly {
        settings,
        clock: Arc::clone(&gauges.clock),
        fail_closed: gauges.fail_closed,
        windows,
        check_and_increment_script: None,
        gauges,
        admission,
        adjustments,
        model_groups: Box::new(NoPorts),
        batch_limiter: Mutex::<Option<Arc<dyn CallTypeRateLimiter>>>::new(None),
    })
}

// a RateLimitPreCallHook over fake caches with no registered scripts, so the in-memory fallbacks run
#[must_use]
pub(crate) fn fake_limiter() -> FakeLimiter {
    let cache = Arc::new(FakeCache::default());
    let assembly = fake_assembly(&cache);
    let hook = Arc::new(RateLimitPreCallHook {
        assembly,
        model_groups: Arc::new(NoPorts),
        agents: Arc::new(NoPorts),
        health: Arc::new(NoPorts),
        error_threshold_per_minute: 1,
        tags: Arc::new(NoPorts),
        translation: Arc::new(NoPorts),
        responses: Arc::new(NoPorts),
        input_tokens: Arc::new(NoPorts),
        native: Arc::new(NoPorts),
        router: None,
        tasks: Arc::new(TaskTracker::new()),
    });
    FakeLimiter {
        hook,
        batch_store: Arc::new(NoBatchStore),
        #[cfg(test)]
        cache,
    }
}
