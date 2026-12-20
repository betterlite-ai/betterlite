use std::future::Future;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::{JsonObject, ModelInfoLookup, ModelRegistry};
use betterlite_models::price_lookup::PriceLookup;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, resolve};
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;

use crate::complexity_scoring::tier::tier_severity_order;
use crate::deployment_identity::spec::DeploymentSpec;
use crate::routing_baselines::pricing::{deployment_model_info, reference_cost};
use crate::tier_definitions::model::{TierPool, TierSet};

// Baseline: what the counterfactual is called, and which deployment it was; the id only ranks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Baseline {
    pub model: String,
    pub deployment_id: Option<String>,
}

fn text_field<'map>(map: &'map JsonObject, field: &str) -> Option<&'map str> {
    let Some(Json::Text(text)) = map.get(field) else {
        return None;
    };
    (!text.is_empty()).then_some(text.as_str())
}

// canonical_model: provider/model, or None when the pair names no known provider.
#[must_use]
pub fn canonical_model(
    model: &str,
    custom_llm_provider: Option<&str>,
    resolution: &ResolutionContext<'_>,
) -> Option<String> {
    let request = ResolutionRequest {
        model,
        custom_llm_provider,
        api_base: None,
        api_key: None,
    };
    let resolved = resolve(&request, resolution).ok()?;
    Some(format!("{}/{}", resolved.provider.slug(), resolved.model))
}

fn candidate(deployment: &DeploymentSpec, resolution: &ResolutionContext<'_>) -> Option<Baseline> {
    let params = &deployment.litellm_params;
    let model = text_field(&deployment.model_info, "base_model")
        .or_else(|| text_field(params, "base_model"))
        .or_else(|| text_field(params, "model"))?;
    let qualified = canonical_model(model, text_field(params, "custom_llm_provider"), resolution)?;
    Some(Baseline {
        model: qualified,
        deployment_id: deployment.id().map(str::to_owned),
    })
}

// _models_in: a group's deployments as priced candidates; an unknown group is a model name itself.
#[must_use]
pub fn models_in(
    deployments: &[DeploymentSpec],
    group: &str,
    resolution: &ResolutionContext<'_>,
) -> Vec<Baseline> {
    let mut candidates = Vec::new();
    let mut grouped = false;
    for spec in deployments.iter().filter(|entry| entry.model_name == group) {
        grouped = true;
        candidates.extend(candidate(spec, resolution));
    }
    if grouped {
        return candidates;
    }
    canonical_model(group, None, resolution)
        .map(|model| Baseline {
            model,
            deployment_id: None,
        })
        .into_iter()
        .collect()
}

// _hardest_tier_models: the hardest configured built-in tier's pool, or every defined tier of a custom set.
#[must_use]
pub fn hardest_tier_models(set: &TierSet) -> Vec<String> {
    if set.definitions.is_none() {
        return tier_severity_order(set.non_reasoning)
            .iter()
            .rev()
            .filter_map(|tier| set.pools.get(tier.name()))
            .find(|pool| !pool.is_empty())
            .map_or_else(Vec::new, |pool| {
                pool.models()
                    .iter()
                    .map(|entry| entry.model_name.clone())
                    .collect()
            });
    }
    let mut names: Vec<String> = Vec::new();
    let configured = set
        .tier_names()
        .into_iter()
        .filter_map(|tier| set.pools.get(tier))
        .flat_map(TierPool::models);
    for entry in configured {
        if !names.contains(&entry.model_name) {
            names.push(entry.model_name.clone());
        }
    }
    names
}

fn pricier(candidate: &(Decimal, Baseline), best: &(Decimal, Baseline)) -> bool {
    candidate
        .0
        .cmp(&best.0)
        .then_with(|| candidate.1.model.cmp(&best.1.model))
        .then_with(|| candidate.1.deployment_id.cmp(&best.1.deployment_id))
        .is_gt()
}

// Every fact ranking reads, so a resolver never reaches for a global catalog, clock or router.
pub struct BaselineResolver<'run, Lookup> {
    pub deployments: &'run [DeploymentSpec],
    pub registry: &'run mut ModelRegistry,
    pub lookup: &'run Lookup,
    pub prices: &'run (dyn PriceLookup + Sync),
    pub database: &'run TimeZoneDatabase,
}

impl<Lookup> BaselineResolver<'_, Lookup>
where
    Lookup: ModelInfoLookup,
{
    async fn cost(
        &mut self,
        baseline: &Baseline,
        moment: DateTime<Utc>,
        resolution: &ResolutionContext<'_>,
    ) -> Option<Decimal> {
        let info = deployment_model_info(
            baseline.deployment_id.as_deref(),
            &baseline.model,
            self.registry,
            self.lookup,
            resolution,
        )
        .await?;
        reference_cost(&info, &baseline.model, self.prices, self.database, moment)
    }

    // resolve_baseline: the candidate the reference request would have cost the most on, or None.
    #[must_use]
    pub async fn resolve(
        &mut self,
        groups: &[&str],
        resolution: &ResolutionContext<'_>,
        moment: DateTime<Utc>,
    ) -> Option<Baseline> {
        let candidates: Vec<Baseline> = groups
            .iter()
            .flat_map(|group| models_in(self.deployments, group, resolution))
            .collect();
        let mut best: Option<(Decimal, Baseline)> = None;
        for baseline in candidates {
            let Some(cost) = self.cost(&baseline, moment, resolution).await else {
                continue;
            };
            let ranked = (cost, baseline);
            if best.as_ref().is_none_or(|leader| pricier(&ranked, leader)) {
                best = Some(ranked);
            }
        }
        best.map(|(_, baseline)| baseline)
    }
}

// None is unresolved, Some(None) opted out and Some(Some(baseline)) pinned; the alias keeps option_option off.
type PinnedBaseline = Option<Option<Baseline>>;

// savings_baseline: derived once on first use and pinned, or absent when the router opted out.
#[derive(Debug, Default)]
pub struct PinnedSavingsBaseline {
    derive: bool,
    value: PinnedBaseline,
}

impl PinnedSavingsBaseline {
    #[must_use]
    pub const fn new(derive: bool) -> Self {
        Self {
            derive,
            value: None,
        }
    }

    #[must_use]
    pub async fn value<Derive>(&mut self, derive: Derive) -> Option<Baseline>
    where
        Derive: Future<Output = Option<Baseline>>,
    {
        if !self.derive {
            return None;
        }
        if let Some(pinned) = &self.value {
            return pinned.clone();
        }
        let resolved = derive.await;
        self.value = Some(resolved.clone());
        resolved
    }
}
