use std::sync::atomic::{AtomicBool, Ordering};

pub const CUSTOM_AUTH_COMMON_CHECKS_WARNING: &str = "custom_auth is configured but 'custom_auth_run_common_checks' is not set. Problem: budgets, model-access allowlists, and per-model rate limits configured on your DB team/project records will NOT be enforced for custom-auth requests (rate limits set directly on the returned UserAPIKeyAuth still apply). Fix: set 'general_settings.custom_auth_run_common_checks: true'. Docs: https://docs.litellm.ai/docs/proxy/custom_auth";
pub const BUDGET_RESERVATION_DISABLED_INFO: &str = "disable_budget_reservation is enabled: skipping optimistic budget reservation. Budget enforcement is read-time only. Concurrent requests can each pass the spend check before their cost is recorded, so a configured budget may be briefly exceeded under high concurrency. Set disable_budget_reservation to False or remove it to restore hard per-request budget enforcement.";

// the two settings the common-checks warning reads, bundled so one value carries both
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommonChecks {
    pub custom_auth_configured: bool,
    pub run_common_checks: bool,
}

// the two process-wide emission flags, owned by the state slot so every request and startup shares them
#[derive(Debug, Default)]
pub struct LogFlags {
    warning_emitted: AtomicBool,
    reservation_info_emitted: AtomicBool,
}

impl LogFlags {
    pub fn warn_once_if_custom_auth_skips_common_checks(
        &self,
        common: CommonChecks,
    ) -> Option<&'static str> {
        if self.warning_emitted.load(Ordering::SeqCst) {
            return None;
        }
        let message = custom_auth_common_checks_warning(common)?;
        tracing::warn!("{message}");
        self.warning_emitted.store(true, Ordering::SeqCst);
        Some(message)
    }

    pub fn log_once_if_budget_reservation_disabled(&self, disabled: bool) -> Option<&'static str> {
        if self.reservation_info_emitted.load(Ordering::SeqCst) || !disabled {
            return None;
        }
        tracing::info!("{BUDGET_RESERVATION_DISABLED_INFO}");
        self.reservation_info_emitted.store(true, Ordering::SeqCst);
        Some(BUDGET_RESERVATION_DISABLED_INFO)
    }
}

// custom_auth_common_checks_warning: the message exists only when custom auth is configured and common checks are off
pub fn custom_auth_common_checks_warning(common: CommonChecks) -> Option<&'static str> {
    if !common.custom_auth_configured || common.run_common_checks {
        return None;
    }
    Some(CUSTOM_AUTH_COMMON_CHECKS_WARNING)
}
