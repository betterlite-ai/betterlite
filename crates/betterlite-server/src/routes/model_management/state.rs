use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use betterlite_server_ops::config_overlay_port::runtime_overrides::RuntimeOverrides;

use crate::app::spend::cli_writer_store;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::routes::model_info_shared::{build_router, prepare_management};
use crate::state::ServerState;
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
    pub(crate) store: Option<Arc<PostgresStore>>,
    pub(crate) availability: Availability,
    pub(crate) credentials: CredentialSnapshot,
}

impl RouteState {
    pub(crate) fn from_state(state: &Arc<ServerState>) -> Self {
        let settings = &state.config.sections.model_management;
        let router = build_router(&state.config, prepare_management, &state.shared);
        let internal_to_public = router
            .as_deref()
            .map(internal_to_public_names)
            .unwrap_or_default();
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
            internal_to_public,
            store: cli_writer_store(state),
            availability: Availability::default(),
            credentials: CredentialSnapshot::new(Vec::new()),
        }
    }
}

// TeamModelNameTranslator.build_internal_to_public_map: a team-scoped routing key to its public name.
fn internal_to_public_names(router: &ProxyRouter) -> BTreeMap<String, String> {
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
