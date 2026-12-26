use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr as _;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_auth::auth_key_budgets::money::Money;
use betterlite_auth::auth_pricing::cache::ZeroCostCache;
use betterlite_auth::auth_pricing::catalog::{
    ModelGroupCosts, PricingCatalog, PricingDeployment, PricingError,
};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde_json::Number;

use crate::proxy_router::source;
use crate::router_views::RouterViews;

// get_model_group_info, get_model_list and cached_deployment_model_info over the live router, with the bundled cost map behind raw_cost_entry
pub(super) struct RouterPricing {
    views: Arc<Mutex<Option<Arc<RouterViews>>>>,
    cost_entries: BTreeMap<String, JsonObject>,
}
impl RouterPricing {
    #[must_use]
    pub(super) fn new(views: Arc<Mutex<Option<Arc<RouterViews>>>>, catalog: &ModelCatalog) -> Self {
        Self {
            views,
            cost_entries: cost_entries(catalog),
        }
    }
}
impl fmt::Debug for RouterPricing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RouterPricing")
            .field("cost_entries", &self.cost_entries.len())
            .finish_non_exhaustive()
    }
}
impl PricingCatalog for RouterPricing {
    fn model_group_info(&self, model: &str) -> Result<Option<ModelGroupCosts>, PricingError> {
        let Some(router) = self
            .views
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .as_ref()
            .and_then(|views| views.current())
        else {
            return Ok(None);
        };
        match source::model_group_info(&router.router, model) {
            Ok(Some(group)) => Ok(Some(ModelGroupCosts {
                input_cost_per_token: group.input_cost_per_token.map(Money::Finite),
                output_cost_per_token: group.output_cost_per_token.map(Money::Finite),
            })),
            Ok(None) => Ok(None),
            Err(error) => {
                tracing::debug!(%error, "the model group info read failed");
                Err(PricingError::Unavailable)
            }
        }
    }

    fn model_list(&self, model: &str) -> Result<Vec<PricingDeployment>, PricingError> {
        let views = self
            .views
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let Some(router) = views.as_ref().and_then(|held| held.current()) else {
            return Ok(Vec::new());
        };
        let snapshot = router.router.catalog_snapshot();
        let indexes = router.router.indexes_snapshot();
        let rows = router
            .router
            .catalog_queries(&snapshot, &indexes)
            .lookup
            .get_model_list(Some(model), None)
            .map_err(|error| {
                tracing::debug!(%error, "the model list read failed");
                PricingError::Unavailable
            })?;
        Ok(rows
            .into_iter()
            .map(|row| PricingDeployment {
                litellm_params: row.litellm_params,
                model_info: row.model_info,
            })
            .collect())
    }

    fn deployment_model_info(
        &self,
        model_id: &str,
        model_name: &str,
    ) -> Result<Option<JsonObject>, PricingError> {
        let views = self
            .views
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        match views.as_ref().and_then(|held| held.current()) {
            Some(router) => Ok(source::deployment_model_info(
                &router.router,
                model_id,
                model_name,
            )),
            None => Ok(None),
        }
    }

    fn raw_cost_entry(&self, model_id: &str) -> Option<&JsonObject> {
        self.cost_entries.get(model_id)
    }

    fn zero_cost_cache(&self) -> Option<&ZeroCostCache> {
        None
    }
}

// litellm.model_cost's two token-price keys; a key is present only when the catalog declares it
fn cost_entries(catalog: &ModelCatalog) -> BTreeMap<String, JsonObject> {
    let mut entries = BTreeMap::new();
    for (name, entry) in &catalog.entries {
        let mut fields = JsonObject::new();
        for (key, value) in [
            (
                "input_cost_per_token",
                entry.prices.values.input.input_token,
            ),
            (
                "output_cost_per_token",
                entry.prices.values.output.output_token,
            ),
        ] {
            let Some(amount) = value else {
                continue;
            };
            let Ok(number) = Number::from_str(&amount.to_string()) else {
                continue;
            };
            fields.insert(key.to_owned(), Json::Number(number));
        }
        if !fields.is_empty() {
            entries.insert(name.clone(), fields);
        }
    }
    entries
}
