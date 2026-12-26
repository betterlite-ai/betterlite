use std::collections::BTreeSet;
use std::future::Future;

use async_trait::async_trait;

use crate::cooldown_decisions::failure::{ErrorStatus, FailureClass, FailureFacts, Seconds};
use crate::cooldown_policy::direct::{SendLookup, SetCooldown};
use crate::cooldown_policy::service::CooldownCall;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::model_catalog_lookup::lookup::CatalogLookup;
use crate::router_predicates::JsonMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum OptionalPreCallCheck {
    DeploymentAffinity,
    ResponsesApiDeploymentCheck,
    SessionAffinity,
    EncryptedContentAffinity,
    PromptCaching,
    RouterBudgetLimiting,
    EnforceModelRateLimits,
}

// _RUNTIME_TOGGLEABLE_PRE_CALL_CHECKS: only these are removed when a later setting leaves them out.
pub const RUNTIME_TOGGLEABLE: [OptionalPreCallCheck; 3] = [
    OptionalPreCallCheck::PromptCaching,
    OptionalPreCallCheck::EnforceModelRateLimits,
    OptionalPreCallCheck::EncryptedContentAffinity,
];

impl OptionalPreCallCheck {
    // The OptionalPreCallChecks literal of litellm/types/router.py; a name outside it registers nothing.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "deployment_affinity" => Some(Self::DeploymentAffinity),
            "responses_api_deployment_check" => Some(Self::ResponsesApiDeploymentCheck),
            "session_affinity" => Some(Self::SessionAffinity),
            "encrypted_content_affinity" => Some(Self::EncryptedContentAffinity),
            "prompt_caching" => Some(Self::PromptCaching),
            "router_budget_limiting" => Some(Self::RouterBudgetLimiting),
            "enforce_model_rate_limits" => Some(Self::EnforceModelRateLimits),
            _ => None,
        }
    }

    // add_optional_pre_call_checks walks the list in order and skips each name outside the literal
    #[must_use]
    pub fn listed(names: &[String]) -> Vec<Self> {
        let mut checks = Vec::with_capacity(names.len());
        for name in names {
            if let Some(check) = Self::from_name(name) {
                checks.push(check);
            }
        }
        checks
    }
}

// The checks add_optional_pre_call_checks has registered; the callbacks themselves belong to their own services.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct EnabledChecks {
    pub checks: BTreeSet<OptionalPreCallCheck>,
}

impl EnabledChecks {
    // add_optional_pre_call_checks unions the requested names and registers each callback at most once.
    pub fn add(&mut self, requested: &[OptionalPreCallCheck]) {
        for check in requested {
            self.checks.insert(*check);
        }
    }

    // set_optional_pre_call_checks drops the toggleable checks the new setting leaves out, then adds what it names.
    pub fn replace(&mut self, requested: Option<&[OptionalPreCallCheck]>) {
        let Some(names) = requested else {
            return;
        };
        for check in RUNTIME_TOGGLEABLE {
            if !names.contains(&check) {
                self.checks.remove(&check);
            }
        }
        self.add(names);
    }
}

#[derive(Clone, Debug, thiserror::Error, PartialEq, Eq)]
pub enum PreCallError {
    #[error("deployment {deployment_id} is over its limit")]
    RateLimited { deployment_id: String, status: u16 },
    #[error("{message}")]
    Failed { message: String },
}

#[async_trait]
pub trait DeploymentPreCallCheck: Send + Sync {
    fn check(&self, deployment: &DeploymentSpec, request: &JsonMap) -> Result<(), PreCallError>;

    async fn async_check(
        &self,
        deployment: &DeploymentSpec,
        request: &JsonMap,
    ) -> Result<(), PreCallError>;
}

// The deployment under pre-call checks, the request they read in place of LiteLLM's request contextvar, and the router's checks in registration order.
pub struct PreCallChecks<'check> {
    pub deployment: &'check DeploymentSpec,
    pub request: &'check JsonMap,
    pub checks: &'check [&'check dyn DeploymentPreCallCheck],
}

impl<'check> PreCallChecks<'check> {
    // routing_strategy_checks: every registered check runs in order and the first failure stops the request.
    pub fn run(&self) -> Result<(), PreCallError> {
        self.checks
            .iter()
            .try_for_each(|check| check.check(self.deployment, self.request))
    }

    // async_routing_strategy_checks: a rate limit sets the cooldown before the same error goes up.
    pub fn run_async<'call>(
        &'call self,
        cooldown: &'call dyn SetCooldown,
        lookup: &CatalogLookup<'call>,
        cooldown_time: Seconds,
    ) -> impl Future<Output = Result<(), PreCallError>> + Send + use<'call, 'check> {
        let direct = SendLookup {
            catalog: lookup.catalog,
            model_group_alias: lookup.model_group_alias,
            routing_groups: lookup.routing_groups,
        };
        async move {
            let Some(failure) = first_async_failure(self).await else {
                return Ok(());
            };
            let Some((deployment_id, status)) = rate_limit(&failure) else {
                return Err(failure);
            };
            let deployment = deployment_id.to_owned();
            let facts = FailureFacts {
                class: FailureClass::RateLimit,
                status: ErrorStatus::Code(i64::from(status)),
                advisor_orchestration: false,
                background_response_cost_poll: false,
                wrapped_exception: None,
                caller_timeout: None,
            };
            let message = failure.to_string();
            let call = CooldownCall {
                deployment_id: &deployment,
                failure: &facts,
                exception: &message,
                time_to_cooldown: Some(cooldown_time),
                requested_model_group: None,
            };
            if let Err(error) = direct.set_cooldown(cooldown, &call).await {
                tracing::debug!("the pre-call rate limit cooldown could not be set: {error}");
            }
            Err(failure)
        }
    }
}

async fn first_async_failure(calls: &PreCallChecks<'_>) -> Option<PreCallError> {
    for check in calls.checks {
        if let Err(failure) = check.async_check(calls.deployment, calls.request).await {
            return Some(failure);
        }
    }
    None
}

const fn rate_limit(failure: &PreCallError) -> Option<(&str, u16)> {
    match failure {
        PreCallError::RateLimited {
            deployment_id,
            status,
        } => Some((deployment_id.as_str(), *status)),
        PreCallError::Failed { .. } => None,
    }
}
