mod cache;
pub(crate) mod tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use rust_decimal::Decimal;
use thiserror::Error;

use crate::budget_windows::budget::BudgetDeployment;
use crate::budget_windows::keys::{deployment_keys, provider_keys, tag_keys};
use crate::budget_windows::service::{BudgetWindows, CacheKeys};
use crate::deployment_identity::spec::DeploymentSpec;
use crate::router_core::candidates::CandidateSet;
use crate::routing_budget_state::spend_redis::{SpendRead, SpendRedis};

// RouterErrors.no_deployments_with_provider_budget_routing, the ValueError the filter raises when nothing is left
#[derive(Clone, Copy, Debug, Error, Eq, PartialEq)]
#[error("No deployments available - crossed budget")]
pub struct BudgetExceeded;

// _track_provider_remaining_budget_prometheus: every provider row the filter judges, with its spend and limit
pub trait BudgetObserver: Send + Sync {
    fn provider_budget(&self, provider: &str, spend: Decimal, limit: Decimal);
}

pub trait ProviderLookup: Sync {
    fn lookup(&self, deployments: &[DeploymentSpec]) -> Vec<Option<String>>;
}

// Where litellm.callbacks lists RouterBudgetLimiting against the deployment affinity and prompt caching checks
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum BudgetPosition {
    // Router.__init__ appends router_budget_limiting after every check the config lists
    #[default]
    AfterAffinity,
    // optional_pre_call_checks names router_budget_limiting ahead of prompt_caching
    BeforePromptAffinity,
    // model_group_affinity_config alone registers the affinity check after the listed ones
    BeforeAffinity,
}

// The budget callback a router registered, and its place among the callback filters
pub struct BudgetStage<'call> {
    pub filter: Filter<'call, &'call dyn WindowSource>,
    pub position: BudgetPosition,
}

pub trait WindowSource: Sync {
    fn snapshot(&self) -> Arc<BudgetWindows>;
}

impl WindowSource for ArcSwap<BudgetWindows> {
    fn snapshot(&self) -> Arc<BudgetWindows> {
        self.load_full()
    }
}

impl WindowSource for BudgetWindows {
    fn snapshot(&self) -> Arc<BudgetWindows> {
        Arc::new(self.clone())
    }
}

pub struct Filter<'call, Windows = Arc<BudgetWindows>> {
    pub windows: Windows,
    pub cache: &'call dyn SpendRedis,
    pub providers: &'call dyn ProviderLookup,
    pub observer: Option<&'call dyn BudgetObserver>,
}

// The callback stage borrows its services, but a pending cache read must keep the windows it planned against.
impl Filter<'_, &dyn WindowSource> {
    pub async fn filter(
        &self,
        pool: CandidateSet,
        tags: &[String],
    ) -> Result<CandidateSet, BudgetExceeded> {
        let selection = Filter {
            windows: self.windows.snapshot(),
            cache: self.cache,
            providers: self.providers,
            observer: self.observer,
        };
        selection.filter(pool, tags).await
    }
}

impl Filter<'_> {
    pub async fn filter(
        &self,
        mut pool: CandidateSet,
        tags: &[String],
    ) -> Result<CandidateSet, BudgetExceeded> {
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
        let tags_allowed = self.tags_allowed(tags, &spends);
        let mut providers = plan.deployment_providers.iter();
        pool.deployments.retain(|deployment| {
            let provider = providers.next().and_then(Option::as_deref);
            if !self.provider_allowed(provider, &plan, &spends) || !tags_allowed {
                return false;
            }
            let Some((id, budget)) = deployment
                .id()
                .and_then(|id| plan.deployment_configs.get_key_value(id))
            else {
                return true;
            };
            let key = deployment_keys(id, &budget.period).spend;
            within(spends.get(&key).copied().flatten(), budget.max_budget)
        });
        if pool.deployments.is_empty() {
            return Err(BudgetExceeded);
        }
        Ok(pool)
    }

    fn tags_allowed(&self, tags: &[String], spends: &BTreeMap<String, Option<Decimal>>) -> bool {
        let configured = self.windows.tag.as_ref();
        tags.iter()
            .filter_map(|tag| Some((tag, configured?.get(tag)?)))
            .all(|(tag, budget)| {
                let key = tag_keys(tag, &budget.period).spend;
                budget
                    .max_budget
                    .is_none_or(|limit| within(spends.get(&key).copied().flatten(), limit))
            })
    }

    fn plan(&self, pool: &CandidateSet, tags: &[String]) -> CacheKeys {
        let providers = self
            .windows
            .provider
            .as_ref()
            .map(|_| self.providers.lookup(&pool.deployments));
        let deployments: Vec<_> = pool
            .deployments
            .iter()
            .enumerate()
            .map(|(index, spec)| BudgetDeployment {
                model_id: spec.id(),
                provider: providers.as_ref().and_then(|names| {
                    let name = names.get(index).and_then(Option::as_deref);
                    if name.is_none() {
                        tracing::warn!("provider could not be resolved for budget filtering");
                    }
                    name
                }),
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
        let used = spends.get(&key).copied().flatten();
        if let Some(observer) = self.observer {
            observer.provider_budget(provider, used.unwrap_or_default(), limit);
        }
        within(used, limit)
    }
}

fn within(spend: Option<Decimal>, limit: Decimal) -> bool {
    if limit.is_zero() {
        return true;
    }
    spend.unwrap_or_default() < limit
}
