use std::sync::Arc;

use betterlite_config::types::Config;
use betterlite_models::source::derived::CatalogDerived;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_router::generalization_integration::error::GeneralizationError;
use betterlite_router::generalization_integration::model_generalizations::ModelGeneralizations;
use betterlite_router::least_busy::LeastBusy;
use betterlite_router::router_core::services::RouteServices;

use crate::routing::least_busy::build;
use crate::routing::model_generalizations::GeneralizationServices;

mod tests;

// The routing state one server serves: the generalization rules its config installed, and the in-flight counters
pub struct RoutingState {
    // none when the config names no rules, so the rules of the map the store holds apply
    configured: Option<Arc<GeneralizationServices>>,
    cost_map_rules: CatalogDerived<Arc<GeneralizationServices>>,
    model_cost: Arc<CatalogStore>,
    least_busy: Option<Arc<LeastBusy>>,
}

// the services one route reads, with the rules that applied when the route started
pub struct RoutingServices {
    generalizations: Arc<GeneralizationServices>,
    least_busy: Option<Arc<LeastBusy>>,
}

impl RoutingState {
    // a rule document that cannot be installed is logged, and the server serves no rules instead of failing to start
    #[must_use]
    pub fn new(config: &Config, model_cost: Arc<CatalogStore>) -> Self {
        let mut state = Self {
            configured: Some(Arc::default()),
            cost_map_rules: CatalogDerived::default(),
            model_cost,
            least_busy: None,
        };
        if let Err(error) = state.reload(config) {
            tracing::error!(%error, "the configured fallback_generalizations rules are unreadable");
        }
        state
    }

    // A failed reload leaves the served rules untouched, and a config naming none takes the loaded cost map's own.
    pub fn reload(&mut self, config: &Config) -> Result<(), GeneralizationError> {
        self.least_busy = build(config);
        let section = &config.sections.model_generalizations;
        if section.rules.is_empty() {
            self.configured = None;
            return Ok(());
        }
        let mut configured = GeneralizationServices::default();
        configured.reload(section)?;
        self.configured = Some(Arc::new(configured));
        Ok(())
    }

    #[must_use]
    pub fn services(&self) -> RoutingServices {
        let least_busy = self.least_busy.clone();
        if let Some(configured) = &self.configured {
            return RoutingServices {
                generalizations: Arc::clone(configured),
                least_busy,
            };
        }
        let snapshot = self.model_cost.load();
        let rules = self.cost_map_rules.get(&snapshot, installed_cost_map_rules);
        RoutingServices {
            generalizations: Arc::clone(rules.as_ref()),
            least_busy,
        }
    }
}

// A cost map whose rules fail to install leaves the rules the router already serves untouched.
fn installed_cost_map_rules(
    snapshot: &CatalogSnapshot,
    previous: Option<&Arc<GeneralizationServices>>,
) -> Arc<GeneralizationServices> {
    let mut installed = GeneralizationServices::default();
    if let Err(error) = installed.reload_cost_map(&snapshot.catalog.generalizations) {
        tracing::error!(%error, "the loaded cost map's fallback_generalizations rules are unreadable");
        return previous.map_or_else(Arc::default, Arc::clone);
    }
    Arc::new(installed)
}

impl RouteServices for RoutingServices {
    fn model_generalizations(&self) -> Option<&ModelGeneralizations> {
        self.generalizations.model_generalizations()
    }

    fn least_busy(&self) -> Option<Arc<LeastBusy>> {
        self.least_busy.clone()
    }
}
