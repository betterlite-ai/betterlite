use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use betterlite_auth::auth_model_grants::fallback::RouterFallbackAccessCheck;
use betterlite_auth::auth_model_grants::source_adapter::user_api_key_auth_from_request;
use betterlite_auth::auth_model_patterns::decision::ModelAccessContext;
use betterlite_auth::auth_model_patterns::pattern::CatalogProviderInference;
use betterlite_auth::auth_model_patterns::view::{DeploymentView, ModelAccessView};
use betterlite_auth::entity_model_access::resolved::ResolvedDeps;
use betterlite_auth::fallback_budget::{
    FallbackBudgetSettings, RouterFallbackBudgetCheck, enforced_by_general_settings,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::{JsonValue, Section, SettingsStore};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_router::fallback_attempts::hops::{FallbackAccessCheck, FallbackBudgetCheck};
use betterlite_router::router_predicates::JsonMap;

use crate::api::file_content_route::catalog::ConfigCatalog;
use crate::app::spend::cli_writer_store;
use crate::state::ServerState;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::central_auth_checks::fetches::now;
use crate::state::entity_model_access::content::view::access_view;

mod tests;

// the proxy's router_fallback_access_check over the live server state, held weakly so the router keeps no cycle
pub struct FallbackAccess {
    pub state: Weak<ServerState>,
}

#[async_trait]
impl FallbackAccessCheck for FallbackAccess {
    async fn authorized(&self, model_group: &str, request: &JsonMap) -> bool {
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        if !state.auth_model_grants.enforce_fallback_model_access {
            return true;
        }
        let data = request_data(request);
        let Some(token) = user_api_key_auth_from_request(&data) else {
            return true;
        };
        let Some(ports) = install_ports(&state) else {
            return false;
        };
        authorized_with_state(&state, ports.as_ref(), &token, model_group).await
    }
}

// what the key model rule builds, over the ports installed for this fallback call
async fn authorized_with_state(
    state: &Arc<ServerState>,
    ports: &CentralPorts,
    token: &UserAPIKeyAuth,
    model_group: &str,
) -> bool {
    let Some(view) = access_view_for(state, model_group) else {
        return false;
    };
    let snapshot = state.shared.model_cost.load();
    let provider = CatalogProviderInference {
        catalog: Some(&snapshot.catalog),
    };
    let view_ref: &dyn ModelAccessView = &view;
    let context = ModelAccessContext {
        view: Some(view_ref),
        global_model_aliases: &state.config.sections.pre_call.model_alias_map,
        compaction: None,
        provider: &provider,
        max_recurse_depth: state.auth_model_patterns.max_recurse_depth,
    };
    let admission = ports.member_checks.admission(&context);
    let deps = ResolvedDeps {
        teams: Some(ports.team_lookup.as_ref()),
        projects: Some(ports.org.as_ref()),
        admission: Some(&admission),
        now: now(),
    };
    RouterFallbackAccessCheck {
        is_enforced: true,
        token: Some(token),
        context: &context,
        deps: &deps,
    }
    .call(model_group)
    .await
}

fn access_view_for(state: &ServerState, model_group: &str) -> Option<DeploymentView> {
    match access_view::<ConfigCatalog>(None, &state.config) {
        Ok(view) => Some(view),
        Err(error) => {
            tracing::warn!(
                "Skipping fallback to model={model_group}: authorization lookup failed: {error}"
            );
            None
        }
    }
}

// the proxy's router_fallback_budget_check over the live server state, held weakly so the router keeps no cycle
pub struct FallbackBudget {
    pub state: Weak<ServerState>,
}

#[async_trait]
impl FallbackBudgetCheck for FallbackBudget {
    async fn within_budget(&self, model_group: &str, request: &JsonMap) -> bool {
        let Some(state) = self.state.upgrade() else {
            return false;
        };
        let mut settings = SettingsStore::from(Section::GeneralSettings);
        settings.load_yaml(document_settings(&state.config.document.general_settings));
        let budget_settings: &dyn FallbackBudgetSettings = &settings;
        if !enforced_by_general_settings(budget_settings) {
            return true;
        }
        let data = request_data(request);
        if user_api_key_auth_from_request(&data).is_none() {
            return true;
        }
        let Some(ports) = install_ports(&state) else {
            return false;
        };
        RouterFallbackBudgetCheck {
            is_enforced: enforced_by_general_settings,
            settings: budget_settings,
            spend: ports.collaborators.spend.as_ref(),
            catalog: Some(ports.collaborators.pricing.as_ref()),
        }
        .call(model_group, &data)
        .await
    }
}

fn install_ports(state: &Arc<ServerState>) -> Option<Arc<CentralPorts>> {
    state.virtual_key_auth.central_ports.install(
        state,
        || cli_writer_store(state),
        &state.auth_key_lookup.tasks,
    )
}

fn document_settings(fields: &ConfigObject) -> BTreeMap<String, JsonValue> {
    fields
        .iter()
        .map(|(key, value)| (key.clone(), setting_value(value)))
        .collect()
}

fn setting_value(value: &ConfigValue) -> JsonValue {
    match value {
        ConfigValue::Null => JsonValue::Null,
        ConfigValue::Bool(flag) => JsonValue::Bool(*flag),
        ConfigValue::Number(number) => JsonValue::Number(number.clone()),
        ConfigValue::Text(text) => JsonValue::String(text.clone()),
        ConfigValue::List(items) => JsonValue::Array(items.iter().map(setting_value).collect()),
        ConfigValue::Object(fields) => JsonValue::Object(
            fields
                .iter()
                .map(|(key, field)| (key.clone(), setting_value(field)))
                .collect(),
        ),
    }
}

// the auth services' request map keys objects lexicographically, and the hop's own map keeps insertion order
fn request_data(request: &JsonMap) -> BTreeMap<String, JsonData> {
    request
        .iter()
        .map(|(key, value)| (key.clone(), data(value)))
        .collect()
}

// JsonData mirrors the passthrough JSON exactly, so the walk never rewrites a field on the way in
fn data(value: &Json) -> JsonData {
    match value {
        Json::Null => JsonData::Null,
        Json::Bool(flag) => JsonData::Bool(*flag),
        Json::Number(number) => JsonData::Number(number.clone()),
        Json::Text(text) => JsonData::String(text.clone()),
        Json::List(items) => JsonData::Array(items.iter().map(data).collect()),
        Json::Object(fields) => JsonData::Object(
            fields
                .iter()
                .map(|(key, entry)| (key.clone(), data(entry)))
                .collect(),
        ),
    }
}
