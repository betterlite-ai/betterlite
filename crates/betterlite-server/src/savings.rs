use std::convert::Infallible;
use std::future::{Future, ready};
use std::sync::Arc;

use betterlite_core::cost::completion::lookup::{CatalogLookup, LoadedLookup};
use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{JsonObject, ModelRegistry};
use betterlite_models::price_lookup::{PriceLookup, PriceRecord, PricedModel};
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_models::savings_pricing::context::{ModelIdentity, SavingsPricingContext};
use betterlite_models::tiered_pricing::Scalar;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::deployment_model_info::cache::DiscoveryCache;
use betterlite_router::deployment_model_info::deployment_info::get_deployment_model_info;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::metadata::{ModelMetadataSource, RouterMetadata};
use betterlite_router::routing_baselines::pricing::priced_model;

// The per-deployment price overrides B845 reads, beside the public lookup its fallback goes through.
pub struct DeploymentPricing {
    catalog: Arc<DeploymentCatalog>,
    discovery: DiscoveryCache,
    registry: ModelRegistry,
}

impl Default for DeploymentPricing {
    fn default() -> Self {
        Self {
            catalog: Arc::new(DeploymentCatalog::default()),
            discovery: DiscoveryCache::for_deployments(0),
            registry: ModelRegistry::default(),
        }
    }
}

impl DeploymentPricing {
    async fn deployment_info(
        &self,
        lookup: &CatalogLookup,
        model_id: &str,
        model_name: &str,
    ) -> Option<JsonObject> {
        let view = lookup.load();
        let resolution = lookup.resolution(&view.snapshot);
        let source = PublicModelInfo { lookup: &view };
        let snapshot = CatalogSnapshot {
            catalog: &self.catalog,
        };
        let metadata = RouterMetadata {
            snapshot: &snapshot,
            discovery: &self.discovery,
            registry: &self.registry,
            resolution: &resolution,
            source: &source,
        };
        let mut keys = ModelCostKeys::default();
        get_deployment_model_info(&metadata, model_id, model_name, &mut keys).await
    }

    // B845: the deployment's own entry over the built-in one for the model name it serves.
    async fn price(
        &self,
        lookup: &CatalogLookup,
        model_id: &str,
        model_name: &str,
    ) -> Option<PricedModel> {
        let Some(info) = self.deployment_info(lookup, model_id, model_name).await else {
            tracing::debug!(
                model_id,
                model = model_name,
                "savings: no deployment pricing"
            );
            return None;
        };
        let public = lookup.effective_priced_model(model_name, None);
        let Some(priced) = priced_model(&info, public.as_ref()) else {
            tracing::debug!(
                model_id,
                model = model_name,
                "savings: the deployment pricing is unreadable"
            );
            return None;
        };
        Some(priced)
    }
}

// The savings side of the cost resource: B174 identities, its bound public lookup and a proxy's deployment prices.
pub struct Context<'state> {
    pub lookup: &'state CatalogLookup,
    pub deployments: Option<DeploymentPricing>,
}

impl SavingsPricingContext for Context<'_> {
    fn resolve_model(
        &self,
        model: &str,
        custom_llm_provider: Option<&str>,
    ) -> Option<ModelIdentity> {
        let cost_snapshot = self.lookup.model_cost.load();
        let resolution = self.lookup.resolution(&cost_snapshot);
        let request = ResolutionRequest {
            model,
            custom_llm_provider,
            api_base: None,
            api_key: None,
        };
        let resolved = resolve(&request, &resolution).ok()?;
        Some(ModelIdentity {
            model: resolved.model,
            provider: resolved.provider.slug().to_owned(),
        })
    }

    async fn deployment_price(
        &self,
        deployment_id: Option<&str>,
        model: &str,
    ) -> Option<PricedModel> {
        let deployment = deployment_id?;
        let deployments = self.deployments.as_ref()?;
        deployments.price(self.lookup, deployment, model).await
    }

    fn public_lookup(&self) -> &dyn PriceLookup {
        self.lookup
    }
}

// What B845 calls litellm.get_model_info for a model name: the public entry's scalar prices.
struct PublicModelInfo<'state> {
    lookup: &'state LoadedLookup<'state>,
}

impl ModelMetadataSource for PublicModelInfo<'_> {
    type Error = Infallible;

    fn get_model_info(
        &self,
        model: &str,
        _keys: &mut ModelCostKeys,
    ) -> impl Future<Output = Result<Option<JsonObject>, Infallible>> + Send {
        ready(Ok(self
            .lookup
            .effective_priced_model(model, None)
            .map(|priced| record_to_json(&priced.record))))
    }
}

fn record_to_json(record: &PriceRecord) -> JsonObject {
    record
        .iter()
        .filter_map(|(key, value)| scalar_to_json(value).map(|json| (key.clone(), json)))
        .collect()
}

fn scalar_to_json(value: &Scalar) -> Option<Json> {
    match value {
        Scalar::Null => Some(Json::Null),
        Scalar::Bool(flag) => Some(Json::Bool(*flag)),
        Scalar::Number(number) => Some(Json::Number(number.clone())),
        Scalar::Text(text) => Some(Json::Text(text.clone())),
        Scalar::Array(_) | Scalar::Object(_) => None,
    }
}

mod tests;
