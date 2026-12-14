mod cache;
mod tests;

use std::collections::{BTreeMap, BTreeSet};

use betterlite_logging::registry::CallbackRegistry;
use betterlite_logging::registry::phases::CallbackPhase;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use thiserror::Error;

use crate::access_windows::reservation::reserved_deployments;
use crate::budget_windows::budget::BudgetDeployment;
use crate::budget_windows::keys::{deployment_keys, provider_keys, tag_keys};
use crate::budget_windows::service::{BudgetWindows, CacheKeys};
use crate::context::{self, RouteStage};
use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_core::candidates::CandidateSet;
use crate::router_core::error::RoutingError;
use crate::router_core::route::RouteContext;
use crate::routing_budget_state::spend_redis::{SpendRead, SpendRedis};
use crate::tag_routing::request::tags_from_request_kwargs;

#[derive(Debug, Error)]
pub enum BudgetError {
    #[error("No deployments available - crossed budget")]
    Exceeded,
    #[error(transparent)]
    Routing(#[from] RoutingError),
}

pub struct Observation<'call> {
    pub registry: &'call CallbackRegistry,
    pub record: &'call (dyn Fn(&str, Decimal, Decimal) + Sync),
}

pub struct Filter<'call> {
    pub windows: &'call BudgetWindows,
    pub cache: &'call dyn SpendRedis,
    pub catalog: &'call ModelCatalog,
    pub observer: Option<Observation<'call>>,
}

impl Filter<'_> {
    // The policy pass starts with the eligible pool. A stale affinity pin must never restore a refused deployment.
    pub async fn apply(
        &self,
        eligible: CandidateSet,
        route: &RouteContext<'_>,
        now: DateTime<Utc>,
        database: &TimeZoneDatabase,
    ) -> Result<CandidateSet, BudgetError> {
        let deployments = reserved_deployments(
            route.request.model,
            &eligible.deployments,
            route.request.authority.team_id,
            now,
            database,
        )
        .map_err(RoutingError::Catalog)?;
        let tags = tags_from_request_kwargs(route.policy.prompt.request_kwargs, None);
        let mut pool = self.filter(CandidateSet { deployments }, &tags).await?;
        for stage in [
            RouteStage::DeploymentAffinity,
            RouteStage::PromptAffinity,
            RouteStage::TagRouting,
            RouteStage::RoutingGroups,
        ] {
            pool = context::run(stage, pool, route).await?;
        }
        Ok(pool)
    }

    pub async fn filter(
        &self,
        mut pool: CandidateSet,
        tags: &[String],
    ) -> Result<CandidateSet, BudgetError> {
        if pool.deployments.is_empty() {
            return Ok(pool);
        }
        let plan = self.plan(&pool, tags);
        if plan.keys.is_empty() {
            return Ok(pool);
        }
        let spends = match self.cache.read_spends(&plan.keys).await {
            SpendRead::Values(values) => values,
            SpendRead::Failed => {
                tracing::warn!("budget read unavailable, treating missing spend as zero");
                BTreeMap::new()
            }
        };
        self.retain_allowed(&mut pool, tags, &plan, &spends);
        if pool.deployments.is_empty() {
            return Err(BudgetError::Exceeded);
        }
        Ok(pool)
    }

    fn retain_allowed(
        &self,
        pool: &mut CandidateSet,
        tags: &[String],
        plan: &CacheKeys,
        spends: &BTreeMap<String, Option<Decimal>>,
    ) {
        let spend = |key: &str| spends.get(key).copied().flatten().unwrap_or_default();
        let configured = self.windows.tag.as_ref();
        let tags_allowed = tags
            .iter()
            .filter_map(|tag| Some((tag, configured?.get(tag)?)))
            .all(|(tag, budget)| {
                let used = spend(&tag_keys(tag, &budget.period).spend);
                budget.max_budget.is_none_or(|limit| within(used, limit))
            });
        let mut providers = plan.deployment_providers.iter();
        pool.deployments.retain(|deployment| {
            let provider = providers.next().and_then(Option::as_deref);
            self.provider_allowed(provider, plan, spends)
                && deployment
                    .id()
                    .and_then(|id| plan.deployment_configs.get_key_value(id))
                    .is_none_or(|(id, budget)| {
                        within(
                            spend(&deployment_keys(id, &budget.period).spend),
                            budget.max_budget,
                        )
                    })
                && tags_allowed
        });
    }

    fn plan(&self, pool: &CandidateSet, tags: &[String]) -> CacheKeys {
        let resolution = ResolutionContext {
            catalog: self.catalog,
            known_model_names: &BTreeSet::new(),
            custom_providers: &BTreeSet::new(),
            environment: &BTreeMap::new(),
            registry: JSONProviderRegistry::load(),
            policies: ProviderPolicies::default(),
            globals: GlobalCredentials::default(),
        };
        let providers: Vec<_> = pool
            .deployments
            .iter()
            .map(|spec| {
                self.windows.provider.as_ref()?;
                provider(spec, &resolution)
            })
            .collect();
        let deployments: Vec<_> = pool
            .deployments
            .iter()
            .zip(&providers)
            .map(|(spec, name)| BudgetDeployment {
                model_id: spec.id(),
                provider: name.as_deref(),
            })
            .collect();
        self.windows.cache_keys(&deployments, tags)
    }

    fn provider_allowed(
        &self,
        name: Option<&str>,
        plan: &CacheKeys,
        spends: &BTreeMap<String, Option<Decimal>>,
    ) -> bool {
        let Some((provider, budget)) =
            name.and_then(|key| plan.provider_configs.get_key_value(key))
        else {
            return true;
        };
        // At the pin a duration with no provider limit skips the row before it can enter the output.
        let Some(limit) = budget.budget_limit else {
            return false;
        };
        let key = provider_keys(provider, &budget.period).spend;
        let used = spends.get(&key).copied().flatten().unwrap_or_default();
        if let Some(observer) = &self.observer
            && observer
                .registry
                .phase_identities(CallbackPhase::Success)
                .any(|entry| matches!(entry.class_name.as_str(), "PrometheusLogger" | "prometheus"))
        {
            (observer.record)(provider, used, limit);
        }
        within(used, limit)
    }
}

fn within(spend: Decimal, limit: Decimal) -> bool {
    if limit.is_zero() {
        return true;
    }
    spend < limit
}

fn provider(spec: &DeploymentSpec, context: &ResolutionContext<'_>) -> Option<String> {
    let field = |key: &str| {
        let Some(Json::Text(value)) = spec.litellm_params.get(key) else {
            return None;
        };
        Some(value.as_str())
    };
    let request = ResolutionRequest {
        model: field("model").unwrap_or_default(),
        custom_llm_provider: field("custom_llm_provider"),
        api_base: field("api_base"),
        api_key: None,
    };
    match resolve(&request, context) {
        Ok(resolved) => Some(resolved.provider.slug().to_owned()),
        Err(_error) => {
            tracing::warn!("provider could not be resolved for budget filtering");
            None
        }
    }
}
