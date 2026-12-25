use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_models::source::CatalogStore;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_management::model_listing::team_names::internal_to_public;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::routes::model_info_shared::{build_router, prepare_management};
use crate::state::ServerState;
use crate::state::shared::routed_stores;
use crate::utility_routes::listing::ListingFilters;

// Everything the two model routes read, resolved once when the router is built.
pub(crate) struct RouteState {
    pub(crate) router: Option<Arc<ProxyRouter>>,
    pub(crate) model_list_empty: bool,
    // the deprecation report reads the map this store holds when the request arrives
    pub(crate) model_cost: Arc<CatalogStore>,
    pub(crate) public_model_groups: Option<Vec<String>>,
    // a stored litellm_settings row or a make_public call wins over the config list on the next request
    pub(crate) overrides: Arc<RuntimeOverrides>,
    pub(crate) infer_model_from_keys: bool,
    pub(crate) filters: ListingFilters,
    pub(crate) internal_to_public: BTreeMap<String, String>,
    pub(crate) stores: Option<RoutedStores>,
    pub(crate) credentials: CredentialSnapshot,
    pub(crate) user_model: Option<String>,
}

impl RouteState {
    pub(crate) fn from_state(state: &Arc<ServerState>) -> Self {
        let settings = &state.config.sections.model_management;
        let router = build_router(&state.config, prepare_management, &state.shared);
        let visibility = state.config.sections.model_visibility;
        let team_public =
            team_public_names(router.as_deref(), visibility.use_team_public_model_name);
        let filters = ListingFilters::new(
            Arc::new(CallbackCapabilities::default()),
            &state.config.sections.deployment_catalog.model_group_alias,
        );
        Self {
            router,
            model_list_empty: state.config.model_list.is_empty(),
            model_cost: Arc::clone(&state.shared.model_cost),
            public_model_groups: settings.public_model_groups.clone(),
            overrides: Arc::clone(&state.shared.config_sync.runtime_overrides),
            infer_model_from_keys: settings.infer_model_from_keys,
            filters,
            internal_to_public: team_public,
            stores: routed_stores(state),
            credentials: CredentialSnapshot::new(Vec::new()),
            user_model: state.shared.cli.user_model.clone(),
        }
    }
}

// TeamModelNameTranslator.build_internal_to_public_map over the route's router, the map model_group_info reads
pub(crate) fn team_public_names(
    router: Option<&ProxyRouter>,
    enabled: bool,
) -> BTreeMap<String, String> {
    router.map_or_else(BTreeMap::new, |built| {
        internal_to_public(&built.catalog_snapshot().models, enabled)
    })
}
