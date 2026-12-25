use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::types::Config;
use betterlite_router::deployment_affinity::DeploymentAffinity;
use betterlite_router::model_rate_limits::service::ModelRateLimits;
use betterlite_router::prompt_affinity::service::{PromptAffinity, PromptAffinityDependencies};
use betterlite_router::static_eligibility::optional::{EnabledChecks, OptionalPreCallCheck};

use crate::routing::deployment_affinity;
use crate::routing::model_rate_limits::{self, ModelRateLimitInputs};

pub(crate) mod tests;

// the set add_optional_pre_call_checks and set_optional_pre_call_checks keep, and the applied list it last took
struct Reconciled {
    enabled: EnabledChecks,
    last: Option<Vec<OptionalPreCallCheck>>,
    // DeploymentAffinityCheck sits in Router.optional_callbacks once a flag, a group entry or the marker registered it, and is never removed
    affinity_registered: bool,
}

// Router.optional_callbacks over the running router: each service is built once from the inputs startup reads and answers only while its check is enabled
pub struct OptionalChecks {
    state: Mutex<Reconciled>,
    prompt_affinity: PromptAffinity,
    model_rate_limits: Option<Arc<ModelRateLimits>>,
    deployment_affinity: Option<DeploymentAffinity>,
    // _ensure_deployment_affinity_callback appends the check after every listed one when no global flag registered it first
    pub(crate) affinity_after_listed: bool,
}

impl OptionalChecks {
    // Router.__init__ hands add_optional_pre_call_checks the config's list; the services share the router caches a later list finds again
    #[must_use]
    pub fn from_config(config: &Config, prompt_affinity: PromptAffinityDependencies) -> Self {
        let section = &config.sections.deployment_affinity;
        let mut enabled = EnabledChecks::default();
        let names = section
            .optional_pre_call_checks
            .as_deref()
            .unwrap_or_default();
        enabled.add(&OptionalPreCallCheck::listed(names));
        let flags = deployment_affinity::enabled_flags(&enabled);
        let affinity = deployment_affinity::router_inputs(config);
        let affinity_registered = affinity.as_ref().is_some_and(|inputs| {
            deployment_affinity::configured(section, &flags, inputs.session_marker_in_use)
        });
        let affinity_after_listed = affinity_registered && flags.is_empty();
        Self {
            state: Mutex::new(Reconciled {
                enabled,
                last: None,
                affinity_registered,
            }),
            prompt_affinity: PromptAffinity::from(prompt_affinity),
            model_rate_limits: None,
            deployment_affinity: affinity
                .map(|inputs| deployment_affinity::build(section, flags, inputs)),
            affinity_after_listed,
        }
    }

    // ModelRateLimitingCheck(dual_cache=self.cache) over the stores and io hook startup hands over after the config
    #[must_use]
    pub fn with_model_rate_limits(mut self, inputs: Option<ModelRateLimitInputs>) -> Self {
        self.model_rate_limits = inputs.map(model_rate_limits::build).map(Arc::new);
        self
    }

    // set_optional_pre_call_checks over the running router's applied list: a null or the list it last took changes nothing
    #[must_use]
    pub fn reconcile(&self, applied: Option<&[OptionalPreCallCheck]>) -> bool {
        let Some(requested) = applied else {
            return false;
        };
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.last.as_deref() == Some(requested) {
            return false;
        }
        state.last = Some(requested.to_vec());
        state.enabled.replace(Some(requested));
        let flags = deployment_affinity::enabled_flags(&state.enabled);
        // an existing DeploymentAffinityCheck ORs each requested flag into its own, and a first flag registers it
        if let Some(affinity) = &self.deployment_affinity
            && !flags.is_empty()
        {
            affinity.add_flags(&flags);
            state.affinity_registered = true;
        }
        true
    }

    #[must_use]
    pub fn prompt_affinity(&self) -> Option<&PromptAffinity> {
        self.holds(OptionalPreCallCheck::PromptCaching)
            .then_some(&self.prompt_affinity)
    }

    // the one check the route's model_rate_limits stage and the ModelRateLimitLogger both count on
    #[must_use]
    pub fn model_rate_limit_check(&self) -> Option<&Arc<ModelRateLimits>> {
        self.model_rate_limits
            .as_ref()
            .filter(|_| self.holds(OptionalPreCallCheck::EnforceModelRateLimits))
    }

    #[must_use]
    pub fn deployment_affinity(&self) -> Option<&DeploymentAffinity> {
        self.deployment_affinity.as_ref().filter(|_| {
            self.state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .affinity_registered
        })
    }

    // _RUNTIME_TOGGLEABLE_PRE_CALL_CHECKS leave Router.optional_callbacks when a list drops them, so the set says whether one runs
    fn holds(&self, check: OptionalPreCallCheck) -> bool {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .enabled
            .checks
            .contains(&check)
    }
}
