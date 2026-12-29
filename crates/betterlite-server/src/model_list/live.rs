use std::collections::BTreeSet;
use std::convert::Infallible;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_context_sources::claude::RouterNames;
use betterlite_auth::auth_model_lists::fallbacks::{FallbackError, FallbackGroups};
use betterlite_auth::auth_model_lists::parameters::ModelParameters;
use betterlite_auth::auth_model_lists::wildcard::{DeploymentLookup, WildcardError};
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_models::model_registration::JsonObject;
use betterlite_models::model_registration::builtin::is_generalized_model_info;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_router::cooldown_state::filter::fully_unhealthy_model_names;
use betterlite_router::deployment_model_info::configured::get_configured_strings;
use betterlite_router::deployment_model_info::discovery::CatalogSnapshot;
use betterlite_router::deployment_model_info::listing::get_model_listing_info;
use betterlite_router::fallback_plans::chains::{ProviderNames, get_fallback_model_group};
use betterlite_router::model_catalog_lookup::alias::AliasTarget;
use betterlite_router::model_catalog_lookup::lookup::CatalogLookup;
use betterlite_router::model_group_lookups::access_groups::AccessGroupMap;
use betterlite_router_ports::proxy_router::indexes::RouterIndexes;
use betterlite_router_ports::proxy_router::model_info::RouterModelInfoLookup as _;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_listing::access::{DeploymentListingInfo, ListingRouter};
use betterlite_server_management::model_listing::info::{
    ModelInfoLookupError, ModelInfoSource, ModelInfoSources,
};
use betterlite_server_management::model_visibility::healthy::RouterHealth;

use crate::state::ServerState;

// Group info needs internal names and deployment parameters, while /models expands wildcards by provider.
enum CatalogView {
    Models,
    Groups,
}

pub(crate) struct Live {
    view: CatalogView,
    pub(super) router: Arc<ProxyRouter>,
    pub(super) indexes: Arc<RouterIndexes>,
    pub(super) snapshot: Arc<DeploymentCatalog>,
}

impl Live {
    pub(super) fn current(state: &ServerState) -> Option<Self> {
        let router = state.shared.router.get()?;
        let snapshot = router.catalog_snapshot();
        Some(Self {
            indexes: router.indexes_snapshot(),
            router,
            snapshot,
            view: CatalogView::Models,
        })
    }

    pub(crate) fn groups(router: &Arc<ProxyRouter>) -> Self {
        let snapshot = router.catalog_snapshot();
        Self {
            indexes: router.indexes_snapshot(),
            router: Arc::clone(router),
            snapshot,
            view: CatalogView::Groups,
        }
    }
}

impl DeploymentLookup for Live {
    fn model_rows(
        &self,
        model: &str,
        team_id: Option<&str>,
    ) -> Result<Vec<ModelParameters>, WildcardError> {
        if matches!(self.view, CatalogView::Models) {
            return Ok(Vec::new());
        }
        let queries = self.router.catalog_queries(&self.snapshot, &self.indexes);
        let specs = queries
            .lookup
            .get_model_list(Some(model), team_id)
            .map_err(|_error| WildcardError::Lookup)?;
        let mut rows = Vec::with_capacity(specs.len());
        for spec in &specs {
            rows.push(ModelParameters::parse(&spec.litellm_params)?);
        }
        Ok(rows)
    }
}

impl ListingRouter for Live {
    fn model_names(&self) -> Vec<String> {
        let lookup = self
            .router
            .catalog_queries(&self.snapshot, &self.indexes)
            .lookup;
        let names = match self.view {
            CatalogView::Models => lookup.get_model_names(None),
            CatalogView::Groups => lookup
                .get_model_list(None, None)
                .map(|specs| specs.into_iter().map(|spec| spec.model_name).collect()),
        };
        names.unwrap_or_else(|error| {
            tracing::error!(%error, "cannot read router model names");
            Vec::new()
        })
    }

    fn model_access_groups(&self) -> AccessGroupMap {
        self.router
            .access_groups
            .get_model_access_groups(
                &self
                    .router
                    .catalog_queries(&self.snapshot, &self.indexes)
                    .lookup,
                None,
                None,
                None,
            )
            .unwrap_or_else(|error| {
                tracing::error!(%error, "cannot read router access groups");
                AccessGroupMap::new()
            })
    }

    fn model_group_alias(&self, model: &str) -> Option<String> {
        self.indexes
            .aliases
            .get(model)
            .and_then(AliasTarget::resolved)
            .map(str::to_owned)
    }

    fn listing_info(&self, model: &str) -> Option<DeploymentListingInfo> {
        let catalog = CatalogSnapshot {
            catalog: &self.snapshot,
        };
        let info = get_model_listing_info(&catalog, &self.router.discovery, model)
            .inspect_err(|error| tracing::debug!(%error, "model listing info unavailable"))
            .ok()??;
        Some(DeploymentListingInfo {
            cost_map_keys: info.cost_map_keys,
            max_input_tokens: info.max_input_tokens,
            max_output_tokens: info.max_output_tokens,
        })
    }

    fn configured_mode(&self, model: &str) -> Option<String> {
        get_configured_strings(
            &self
                .router
                .catalog_queries(&self.snapshot, &self.indexes)
                .lookup,
            model,
        )
        .inspect_err(|error| tracing::debug!(%error, "model mode unavailable"))
        .ok()?
        .mode
    }
}

impl RouterNames for Live {
    fn model_group_alias_contains(&self, name: &str) -> bool {
        self.indexes.aliases.contains_key(name)
    }

    fn has_model_id(&self, name: &str) -> bool {
        self.snapshot.id_index.contains_key(name)
    }

    fn candidate_model_ids_for_route(&self, name: &str, team_id: Option<&str>) -> Vec<String> {
        self.router
            .catalog_queries(&self.snapshot, &self.indexes)
            .lookup
            .candidate_model_ids(name, team_id)
            .inspect_err(|error| tracing::debug!(%error, "model candidates unavailable"))
            .unwrap_or_default()
            .into_iter()
            .collect()
    }
}

pub(super) struct Sources<'request> {
    pub(super) state: &'request ServerState,
    pub(super) live: Option<&'request Live>,
}

impl Sources<'_> {
    pub(super) fn lookup(&self) -> Option<CatalogLookup<'_>> {
        self.live.map(|live| {
            live.router
                .catalog_queries(&live.snapshot, &live.indexes)
                .lookup
        })
    }

    pub(super) fn info(&self) -> ModelInfoSources<'_> {
        let config = &self.state.config.sections;
        ModelInfoSources {
            router: self.live.map(|live| -> &dyn ListingRouter { live }),
            cost_map: self,
            fallback_settings: self.live.map(|_| &config.fallback_plans),
            fallback_groups: self,
            created_at: config.anthropic_headers.default_model_created_at_time,
        }
    }
}

impl ModelInfoSource for Sources<'_> {
    fn model_info(&self, model: &str) -> Result<Option<JsonObject>, ModelInfoLookupError> {
        Ok(self
            .live
            .and_then(|live| live.router.model_info(model, None)))
    }

    fn is_generalized(&self, info: &JsonObject) -> bool {
        let Some(live) = self.live else {
            return false;
        };
        let cost_snapshot = live.router.lookup.model_cost.load();
        let resolution = live.router.lookup.resolution(&cost_snapshot);
        let registry = live
            .router
            .registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        is_generalized_model_info(
            &registry.model_cost,
            info,
            &resolution.catalog.generalizations,
        )
    }
}

impl FallbackGroups for Sources<'_> {
    fn fallback_group(
        &self,
        chain: &[FallbackChainEntry],
        model: &str,
    ) -> Result<Option<Vec<String>>, FallbackError> {
        let live = self.live.ok_or(FallbackError::Unresolvable)?;
        let cost_snapshot = live.router.lookup.model_cost.load();
        let context = live.router.lookup.resolution(&cost_snapshot);
        let providers = ProviderNames {
            catalog: context.catalog,
            known_model_names: context.known_model_names,
            custom_providers: context.custom_providers,
            environment: context.environment,
            registry: &context.registry,
        };
        Ok(
            get_fallback_model_group(chain, model, &providers).map(|found| {
                found
                    .targets
                    .into_iter()
                    .map(|target| match target {
                        FallbackTarget::Model(name) => name.clone(),
                        FallbackTarget::Parameters(params) => params.model.clone(),
                    })
                    .collect()
            }),
        )
    }
}

#[async_trait]
impl RouterHealth for Sources<'_> {
    type Error = Infallible;

    async fn fully_unhealthy_model_names(&self) -> Result<BTreeSet<String>, Infallible> {
        let (Some(runtime), Some(live)) = (&self.state.token_limits, self.live) else {
            return Ok(BTreeSet::new());
        };
        let unhealthy = runtime.health.unhealthy().await;
        let settings = &self.state.config.sections.cooldown_decisions;
        Ok(fully_unhealthy_model_names(
            &live.snapshot.models,
            &unhealthy,
            settings.allowed_fails_policy.is_some(),
        ))
    }
}
