use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_config::types::Config;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::catalog_updates::entries::ModelEntry;
use betterlite_router::deployment_identity::stable_id::generate_model_id;
use betterlite_router_ports::proxy_router::router::ProxyRouter;

use crate::app::spend::cli_writer_store;
use crate::guardrails::callback_caps::caps::CallbackCapabilities;
use crate::routes::model_info_shared::build_router;
use crate::state::ServerState;
use crate::utility_routes::listing::ListingFilters;

// Everything the two model routes read, resolved once when the router is built.
pub(crate) struct RouteState {
    pub(crate) router: Option<Arc<ProxyRouter>>,
    pub(crate) model_list_empty: bool,
    pub(crate) catalog: Arc<ModelCatalog>,
    pub(crate) public_model_groups: Option<Vec<String>>,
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
        let router = build_router(&state.config, prepare_management);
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
            catalog: Arc::clone(&state.shared.bundled_catalog),
            public_model_groups: settings.public_model_groups.clone(),
            infer_model_from_keys: settings.infer_model_from_keys,
            filters,
            internal_to_public,
            store: cli_writer_store(state),
            availability: Availability::default(),
            credentials: CredentialSnapshot::new(Vec::new()),
        }
    }
}

// load_config's Router.set_model_list: each config deployment as a row, with an id and without its api key.
fn prepare_management(_config: &Config, entries: &mut [ModelEntry]) {
    for entry in entries {
        if !entry.model_info.contains_key("id") {
            let id = generate_model_id(&entry.model_name, &entry.litellm_params);
            entry.model_info.insert("id".to_owned(), Json::Text(id));
        }
        entry.litellm_params.shift_remove("api_key");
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

#[cfg(test)]
mod tests {
    use betterlite_models::decisions::Json;
    use betterlite_models::model_registration::JsonObject;
    use betterlite_router::catalog_updates::entries::ModelEntry;

    use super::prepare_management;
    use crate::routes::tests::empty_config;

    #[test]
    fn managed_entries_get_an_id_and_lose_their_api_key() {
        let config = empty_config();
        let mut params = JsonObject::new();
        params.insert("api_key".to_owned(), Json::Text("sk-secret".to_owned()));
        let mut entries = vec![ModelEntry {
            model_name: "chat".to_owned(),
            litellm_params: params,
            model_info: JsonObject::new(),
            extra: JsonObject::new(),
        }];
        prepare_management(&config, &mut entries);
        assert!(entries[0].model_info.contains_key("id"));
        assert!(!entries[0].litellm_params.contains_key("api_key"));
    }
}
