use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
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
            stores: routed_stores(state),
            credentials: CredentialSnapshot::new(Vec::new()),
            providers: Arc::clone(&state.auth_model_lists.providers),
            user_model: state.shared.cli.user_model.clone(),
        }
    }
}

// TeamModelNameTranslator.build_internal_to_public_map: a team-scoped routing key to its public name.
pub(crate) fn internal_to_public_names(router: &ProxyRouter) -> BTreeMap<String, String> {
    let snapshot = router.catalog_snapshot();
    let mut names = BTreeMap::new();
    for spec in &snapshot.models {
        let Some(team_id) = text_field(&spec.model_info, "team_id") else {
            continue;
        };
        let Some(public) = text_field(&spec.model_info, "team_public_model_name") else {
            continue;
        };
        let prefix = format!("model_name_{team_id}_");
        if spec.model_name.starts_with(&prefix) {
            names.insert(spec.model_name.clone(), public.to_owned());
        }
    }
    names
}

fn text_field<'row>(row: &'row JsonObject, field: &str) -> Option<&'row str> {
    match row.get(field) {
        Some(Json::Text(value)) if !value.is_empty() => Some(value),
        _ => None,
    }
}
