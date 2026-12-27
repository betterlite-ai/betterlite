use std::sync::{Arc, PoisonError, RwLock};

use crate::cooldown_decisions::failure::Seconds;
use crate::cooldown_decisions::policy::CooldownPolicy;
use crate::router_runtime_settings::applied::{AppliedSettings, AppliedSource};

// the startup cooldown settings under the installed router's runtime allowed_fails and cooldown_time
pub struct AppliedPolicy {
    pub(super) startup: CooldownPolicy,
    pub(super) source: RwLock<Option<Arc<dyn AppliedSource>>>,
}

impl AppliedPolicy {
    // the server attaches its router after RouterCaches built the service, the way B111 attaches its observer
    pub fn attach(&self, source: Arc<dyn AppliedSource>) {
        self.source
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(source);
    }

    // Router.cooldown_time as update_settings left it, the time the health check write and the pre-call rate limit set
    #[must_use]
    pub fn cooldown_time(&self) -> Seconds {
        self.applied_settings()
            .and_then(|applied| applied.cooldown_time)
            .unwrap_or(self.startup.cooldown_time)
    }

    // should_cooldown_based_on_allowed_fails_policy and the failure callback read the router's attributes on every failure
    pub(super) fn current(&self) -> CooldownPolicy {
        let Some(applied) = self.applied_settings() else {
            return self.startup.clone();
        };
        CooldownPolicy {
            allowed_fails: applied.allowed_fails.unwrap_or(self.startup.allowed_fails),
            default_allowed_fails: self.startup.default_allowed_fails,
            cooldown_time: applied.cooldown_time.unwrap_or(self.startup.cooldown_time),
            disable_cooldowns: self.startup.disable_cooldowns,
            allowed_fails_policy: self.startup.allowed_fails_policy.clone(),
            thresholds: self.startup.thresholds.clone(),
        }
    }

    fn applied_settings(&self) -> Option<Arc<AppliedSettings>> {
        let attached = self.source.read().unwrap_or_else(PoisonError::into_inner);
        let source = attached.clone();
        drop(attached);
        source.map(|held| held.applied())
    }
}
