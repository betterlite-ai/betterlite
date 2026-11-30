use std::collections::{BTreeMap, BTreeSet};

use betterlite_auth::auth_key_budgets::money::Money;
use betterlite_auth::auth_pricing::cache::ZeroCostCache;
use betterlite_auth::auth_pricing::catalog::{
    ModelGroupCosts, PricingCatalog, PricingDeployment, PricingError, model_info_id,
};
use betterlite_auth::auth_request_models::catalog::{CatalogError, DeploymentRecord, ModelCatalog};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde::Deserialize;

// the router a case scripts: group costs, deployments per model group, the raw cost map, and its cache
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RouterFixture {
    #[serde(default)]
    pub(crate) groups: BTreeMap<String, GroupFixture>,
    #[serde(default)]
    pub(crate) deployments: BTreeMap<String, Vec<DeploymentFixture>>,
    #[serde(default)]
    pub(crate) costs: BTreeMap<String, JsonObject>,
    #[serde(default)]
    pub(crate) cache: Option<BTreeMap<String, bool>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct GroupFixture {
    #[serde(default)]
    pub(crate) input: Option<f64>,
    #[serde(default)]
    pub(crate) output: Option<f64>,
}

impl GroupFixture {
    fn costs(&self) -> ModelGroupCosts {
        ModelGroupCosts {
            input_cost_per_token: self.input.map(Money::from_f64),
            output_cost_per_token: self.output.map(Money::from_f64),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeploymentFixture {
    #[serde(default)]
    pub(crate) litellm_params: JsonObject,
    #[serde(default)]
    pub(crate) model_info: JsonObject,
}

impl DeploymentFixture {
    fn pricing(&self) -> PricingDeployment {
        PricingDeployment {
            litellm_params: self.litellm_params.clone(),
            model_info: self.model_info.clone(),
        }
    }

    fn record(&self, group: &str) -> DeploymentRecord {
        DeploymentRecord {
            model_name: group.to_owned(),
            custom_llm_provider: text_field(&self.litellm_params, "custom_llm_provider"),
            model: text_field(&self.litellm_params, "model"),
            team_id: text_field(&self.model_info, "team_id"),
            deployment_id: model_info_id(&self.model_info).map(str::to_owned),
        }
    }
}

fn text_field(object: &JsonObject, name: &str) -> Option<String> {
    match object.get(name) {
        Some(Json::Text(text)) => Some(text.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

#[derive(Debug)]
pub(crate) struct ScriptedCatalog {
    groups: BTreeMap<String, ModelGroupCosts>,
    deployments: BTreeMap<String, Vec<PricingDeployment>>,
    records: BTreeMap<String, Vec<DeploymentRecord>>,
    costs: BTreeMap<String, JsonObject>,
    cache: Option<ZeroCostCache>,
}

impl ScriptedCatalog {
    pub(crate) fn new(fixture: &RouterFixture) -> Self {
        let groups = fixture
            .groups
            .iter()
            .map(|(name, group)| (name.clone(), group.costs()))
            .collect();
        let deployments = fixture
            .deployments
            .iter()
            .map(|(name, rows)| {
                let mapped = rows.iter().map(DeploymentFixture::pricing).collect();
                (name.clone(), mapped)
            })
            .collect();
        let records = fixture
            .deployments
            .iter()
            .map(|(name, rows)| {
                let mapped = rows.iter().map(|row| row.record(name)).collect();
                (name.clone(), mapped)
            })
            .collect();
        let cache = fixture.cache.as_ref().map(|entries| {
            let built = ZeroCostCache::default();
            for (model, zero_cost) in entries {
                built.record(model, *zero_cost);
            }
            built
        });
        Self {
            groups,
            deployments,
            records,
            costs: fixture.costs.clone(),
            cache,
        }
    }

    // the deployment get_deployment finds by id, with its model group as its model name
    fn record(&self, model_id: &str) -> Option<DeploymentRecord> {
        self.records
            .values()
            .flatten()
            .find(|record| record.deployment_id.as_deref() == Some(model_id))
            .cloned()
    }
}

impl PricingCatalog for ScriptedCatalog {
    fn model_group_info(&self, model: &str) -> Result<Option<ModelGroupCosts>, PricingError> {
        Ok(self.groups.get(model).copied())
    }

    fn model_list(&self, model: &str) -> Result<Vec<PricingDeployment>, PricingError> {
        Ok(self.deployments.get(model).cloned().unwrap_or_default())
    }

    fn deployment_model_info(
        &self,
        _model_id: &str,
        _model_name: &str,
    ) -> Result<Option<JsonObject>, PricingError> {
        Ok(None)
    }

    fn raw_cost_entry(&self, model_id: &str) -> Option<&JsonObject> {
        self.costs.get(model_id)
    }

    fn zero_cost_cache(&self) -> Option<&ZeroCostCache> {
        self.cache.as_ref()
    }
}

impl ModelCatalog for ScriptedCatalog {
    fn resolve_model_name(&self, model_id: &str) -> Result<Option<String>, CatalogError> {
        Ok(self.record(model_id).map(|record| record.model_name))
    }

    fn deployment(&self, deployment_id: &str) -> Result<Option<DeploymentRecord>, CatalogError> {
        Ok(self.record(deployment_id))
    }

    fn model_names(&self) -> Result<BTreeSet<String>, CatalogError> {
        Ok(self.groups.keys().cloned().collect())
    }

    fn model_list(&self) -> Result<Vec<DeploymentRecord>, CatalogError> {
        Ok(self.records.values().flatten().cloned().collect())
    }
}
