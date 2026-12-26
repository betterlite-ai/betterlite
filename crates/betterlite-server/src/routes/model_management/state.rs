use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_models::source::CatalogStore;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_listing::team_names::internal_to_public;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;
use crate::state::auth_model_lists::CatalogModels;
use crate::state::shared::routed_stores;
use crate::utility_routes::listing::ListingFilters;

// Everything the two model routes read; the router comes from the proxy's handle on each request.
pub(crate) struct RouteState {
    pub(crate) routers: Arc<RouterHandle>,
    // the deprecation report reads the map this store holds when the request arrives
    pub(crate) model_cost: Arc<CatalogStore>,
    pub(crate) public_model_groups: Option<Vec<String>>,
    // a stored litellm_settings row or a make_public call wins over the config list on the next request
    pub(crate) overrides: Arc<RuntimeOverrides>,
    pub(crate) infer_model_from_keys: bool,
    pub(crate) filters: ListingFilters,
    // the group route maps a team-scoped routing key to its public name only when model_visibility turns it on
    pub(crate) use_team_public_model_name: bool,
    pub(crate) stores: Option<RoutedStores>,
    pub(crate) credentials: CredentialSnapshot,
    // the Slot's provider listing, which a wildcard group expands through as /models does
    pub(crate) providers: Arc<CatalogModels>,
    pub(crate) user_model: Option<String>,
}

impl RouteState {
    pub(crate) fn from_state(state: &Arc<ServerState>) -> Self {
        let settings = &state.config.sections.model_management;
        let filters = ListingFilters::new(
            Arc::new(CallbackCapabilities::default()),
            &state.config.sections.deployment_catalog.model_group_alias,
        );
        Self {
            routers: Arc::clone(&state.shared.router),
            model_cost: Arc::clone(&state.shared.model_cost),
            public_model_groups: settings.public_model_groups.clone(),
            overrides: Arc::clone(&state.shared.config_sync.runtime_overrides),
            infer_model_from_keys: settings.infer_model_from_keys,
            filters,
            use_team_public_model_name: state
                .config
                .sections
                .model_visibility
                .use_team_public_model_name,
            stores: routed_stores(state),
            credentials: CredentialSnapshot::new(Vec::new()),
            providers: Arc::clone(&state.auth_model_lists.providers),
            user_model: state.shared.cli.user_model.clone(),
        }
    }
}

// TeamModelNameTranslator.build_internal_to_public_map over the router one request read, the map model_group_info reads
pub(crate) fn team_public_names(
    router: Option<&ProxyRouter>,
    enabled: bool,
) -> BTreeMap<String, String> {
    router.map_or_else(BTreeMap::new, |built| {
        internal_to_public(&built.catalog_snapshot().models, enabled)
    })
}
