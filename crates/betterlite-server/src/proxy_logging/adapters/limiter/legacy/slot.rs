use betterlite_rate_limit::pre_call_hook::RateLimitPreCallHook;
use tokio::sync::{OnceCell, SetError};

use crate::proxy_logging::adapters::LimiterHookSet;
use crate::proxy_logging::adapters::limiter::LimiterLoggers;
use crate::proxy_logging::state::ProxyLoggingError;

use super::LegacyLimiter;

pub(crate) enum InstalledLimiter {
    V3(LimiterHookSet<RateLimitPreCallHook>),
    Legacy(LegacyLimiter),
}

pub(crate) struct LimiterSlot {
    pub(crate) inner: OnceCell<InstalledLimiter>,
}

impl LimiterSlot {
    // the v3-only readers and lifecycle tests still read the v3 hook set through this accessor
    pub(crate) fn get(&self) -> Option<&LimiterHookSet<RateLimitPreCallHook>> {
        match self.inner.get() {
            Some(InstalledLimiter::V3(set)) => Some(set),
            Some(InstalledLimiter::Legacy(_)) | None => None,
        }
    }

    pub(crate) fn install(&self, limiter: InstalledLimiter) -> Result<(), ProxyLoggingError> {
        match self.inner.set(limiter) {
            Ok(()) => Ok(()),
            Err(SetError::AlreadyInitializedError(_) | SetError::InitializingError(_)) => {
                Err(ProxyLoggingError::LimiterAlreadyInstalled)
            }
        }
    }

    pub(crate) fn loggers(&self) -> Option<LimiterLoggers<'_>> {
        let installed = self.inner.get()?;
        match installed {
            InstalledLimiter::V3(v3) => Some(LimiterLoggers::V3(&v3.callbacks)),
            InstalledLimiter::Legacy(legacy) => Some(LimiterLoggers::Legacy(legacy)),
        }
    }
}
