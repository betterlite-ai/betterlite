mod admissions;
pub mod cache;
pub mod catalog;
mod console;
pub mod events;
pub mod handler;
pub mod ports;
pub(crate) mod slot;

mod tests;

use std::io;
use std::sync::Arc;

use betterlite_auth::auth_limit_inputs::deployment::DeploymentLimitCatalog;
use betterlite_auth::rejection_provider::{DeploymentSnapshot, ProviderResolution};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_logging::registry::identity::{Attribute, CallbackIdentity};
use betterlite_rate_limit::legacy_admission::LegacyAdmission;
use betterlite_rate_limit::legacy_completion_accounting::counter_cache::CounterCache;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::clock::{
    LegacyClock, SystemLegacyClock,
};
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::usage_cache::LegacyUsageCache;
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::verbose::{
    SystemVerboseConsole, VerboseConsole,
};
use betterlite_rate_limit::rate_limiters::legacy_rate_limit_counters::{
    LegacyHandlerFields, LegacyRateLimitHandler,
};
use betterlite_rate_limit::windowed_admission::UuidSlotIds;
use indexmap::IndexMap;
use tokio::sync::Semaphore;
use tokio_util::task::TaskTracker;

use self::admissions::LegacyAdmissions;
use self::cache::LegacyDualCache;
use self::catalog::HandleDeploymentLimitCatalog;
use self::console::{BoundedVerboseConsole, MAX_PENDING_VERBOSE_LINES};
use self::handler::LegacyHandler;
use self::ports::{HandleDeploymentSnapshot, HandleProviderResolution};
use crate::guardrails::callback_caps::traits::ProxyCallback;
use crate::proxy_router::handle::RouterHandle;

pub const CLASS_NAME: &str = "_PROXY_MaxParallelRequestsHandler";

// LiteLLM's one _PROXY_MaxParallelRequestsHandler instance as proxy hook, success logger and failure logger
pub struct LegacyLimiter {
    pub handler: Arc<LegacyHandler>,
    pub proxy_hook: Arc<dyn ProxyCallback>,
    pub success: Arc<dyn CallbackLogger>,
    pub failure: Arc<dyn CallbackLogger>,
    pub catalog: Arc<HandleDeploymentLimitCatalog>,
}

pub struct LegacyLimiterInputs {
    pub usage_cache: Arc<DualCache<LocalMemoryOps>>,
    pub router: Arc<RouterHandle>,
    pub tasks: Arc<TaskTracker>,
    pub set_verbose: bool,
}

#[must_use]
pub fn logger_identity(phase: &str) -> CallbackIdentity {
    CallbackIdentity {
        class_name: CLASS_NAME.to_owned(),
        attributes: IndexMap::from([(String::from("phase"), Attribute::Text(phase.to_owned()))]),
    }
}

#[must_use]
pub fn legacy_limiter(inputs: LegacyLimiterInputs) -> LegacyLimiter {
    let verbose: Arc<dyn VerboseConsole> = Arc::new(BoundedVerboseConsole {
        console: Arc::new(SystemVerboseConsole {
            writer: io::stdout(),
        }),
        tasks: Arc::clone(&inputs.tasks),
        pending: Arc::new(Semaphore::new(MAX_PENDING_VERBOSE_LINES)),
    });
    legacy_limiter_with_ports(inputs, Arc::new(SystemLegacyClock), verbose)
}

fn legacy_limiter_with_ports(
    inputs: LegacyLimiterInputs,
    clock: Arc<dyn LegacyClock>,
    verbose: Arc<dyn VerboseConsole>,
) -> LegacyLimiter {
    let cache = Arc::new(LegacyDualCache {
        cache: inputs.usage_cache,
    });
    let usage: Arc<dyn LegacyUsageCache> = Arc::<LegacyDualCache>::clone(&cache);
    let counters: Arc<dyn CounterCache> = cache;
    let catalog = Arc::new(HandleDeploymentLimitCatalog {
        router: Arc::clone(&inputs.router),
    });
    let registry = Arc::new(LegacyAdmissions::new(
        Arc::clone(&clock),
        Arc::new(UuidSlotIds),
    ));
    let handler = build_handler(inputs.router, usage, inputs.set_verbose, clock, verbose);
    let limit_port: Arc<dyn DeploymentLimitCatalog + Send + Sync> =
        Arc::<HandleDeploymentLimitCatalog>::clone(&catalog);
    let admission = LegacyAdmission {
        handler,
        tasks: inputs.tasks.as_ref().clone(),
        catalog: Some(limit_port),
    };
    wire_limiter(admission, counters, catalog, registry)
}

fn wire_limiter(
    admission: LegacyAdmission,
    counters: Arc<dyn CounterCache>,
    catalog: Arc<HandleDeploymentLimitCatalog>,
    registry: Arc<LegacyAdmissions>,
) -> LegacyLimiter {
    let object = Arc::new(LegacyHandler {
        admission,
        counters,
        catalog: Arc::clone(&catalog),
        admissions: registry,
    });
    let proxy_hook: Arc<dyn ProxyCallback> = Arc::<LegacyHandler>::clone(&object);
    let success: Arc<dyn CallbackLogger> = Arc::<LegacyHandler>::clone(&object);
    let failure: Arc<dyn CallbackLogger> = Arc::<LegacyHandler>::clone(&object);
    LegacyLimiter {
        handler: object,
        proxy_hook,
        success,
        failure,
        catalog,
    }
}

fn build_handler(
    router: Arc<RouterHandle>,
    usage: Arc<dyn LegacyUsageCache>,
    set_verbose: bool,
    clock: Arc<dyn LegacyClock>,
    verbose: Arc<dyn VerboseConsole>,
) -> LegacyRateLimitHandler {
    let native: Arc<dyn ProviderResolution> = Arc::new(HandleProviderResolution {
        router: Arc::clone(&router),
    });
    let snapshot: Arc<dyn DeploymentSnapshot> = Arc::new(HandleDeploymentSnapshot { router });
    LegacyRateLimitHandler::new(LegacyHandlerFields {
        internal_usage_cache: usage,
        clock,
        verbose,
        set_verbose,
        native,
        router: Some(snapshot),
    })
}
