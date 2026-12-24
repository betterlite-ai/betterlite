use std::sync::{Arc, PoisonError};

use crate::cooldown_decisions::failure::Seconds;
use crate::cooldown_decisions::policy::CooldownPolicy;
use crate::cooldown_policy::service::CooldownPolicyService;
use crate::router_runtime_settings::applied::{AppliedSettings, AppliedSource};
use crate::routing_state::delta::DeltaStore;

impl<S: DeltaStore + 'static> CooldownPolicyService<S> {
    // the server attaches its router after RouterCaches built the service, the way B111 attaches its observer
    pub fn attach_applied(&self, source: Arc<dyn AppliedSource>) {
        self.applied
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .replace(source);
    }

    // Router.cooldown_time as update_settings left it, the time the health check write and the pre-call rate limit set
    #[must_use]
    pub fn cooldown_time(&self) -> Seconds {
        self.applied_settings()
            .and_then(|applied| applied.cooldown_time)
            .unwrap_or(self.settings.cooldown_time)
    }

    // should_cooldown_based_on_allowed_fails_policy and the failure callback read the router's attributes on every failure
    pub(super) fn effective_policy(&self) -> CooldownPolicy {
        let Some(applied) = self.applied_settings() else {
            return self.settings.clone();
        };
        CooldownPolicy {
            allowed_fails: applied.allowed_fails.unwrap_or(self.settings.allowed_fails),
            default_allowed_fails: self.settings.default_allowed_fails,
            cooldown_time: applied.cooldown_time.unwrap_or(self.settings.cooldown_time),
            disable_cooldowns: self.settings.disable_cooldowns,
            allowed_fails_policy: self.settings.allowed_fails_policy.clone(),
            thresholds: self.settings.thresholds.clone(),
        }
    }

    fn applied_settings(&self) -> Option<Arc<AppliedSettings>> {
        let attached = self.applied.read().unwrap_or_else(PoisonError::into_inner);
        let source = attached.clone();
        drop(attached);
        source.map(|held| held.applied())
    }
}
