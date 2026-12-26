use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_model_patterns::view::{Deployment, DeploymentView, ModelGroupAlias};
use betterlite_config::sections::team_admin_fields::EDITABLE_FIELDS_SETTING;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_secrets::secret_codec::CipherSettings;
use betterlite_server_base::audit_events::callbacks::AuditTaskSpawner;
use betterlite_server_base::audit_events::sink::AuditEventSink;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::organization_members::service::MemberDefaults;
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;
use betterlite_server_spend::budget_api::postgres::PostgresBudgetStore;
use betterlite_server_spend::budget_api::store::BudgetStore;
use jiff::tz::TimeZoneDatabase;

use crate::state::ServerState;
use crate::state::audit_sink;
use crate::state::auth_key_lookup::Slot;
use crate::state::shared::routed_stores;

// The collaborators one /team/update request reads, resolved once when the router is built.
pub(crate) struct TeamUpdateRouteState {
    pub(super) server: Arc<ServerState>,
    pub(super) stores: Option<RoutedStores>,
    pub(super) budget: Option<Arc<dyn BudgetStore>>,
    pub(super) access: Option<TeamAccess>,
    pub(super) global_model_aliases: BTreeMap<String, String>,
    // an organization move infers providers over the map this store holds when the request arrives
    pub(super) model_cost: Arc<CatalogStore>,
    pub(super) router_configured: bool,
    pub(super) member_defaults: MemberDefaults,
    pub(super) invalidation: Option<Arc<AuthInvalidation>>,
    pub(super) inflight: MembershipInflight<()>,
    pub(super) audit: Option<Arc<AuditEventSink>>,
    pub(super) audit_spawner: Arc<dyn AuditTaskSpawner>,
    pub(super) cipher: CipherSettings,
    pub(super) general: GeneralSettingsMap,
    pub(super) zones: TimeZoneDatabase,
}

#[cfg_attr(test, mutants::skip)]
impl TeamUpdateRouteState {
    pub(super) fn build(state: &Arc<ServerState>) -> Self {
        let stores = routed_stores(state);
        let parts = audit_sink::Slot::parts(state);
        let budget = stores.as_ref().map(|routed| -> Arc<dyn BudgetStore> {
            Arc::new(PostgresBudgetStore {
                stores: routed.clone(),
            })
        });
        let access = state
            .auth_key_validation
            .user_lookup(state, None)
            .map(TeamAccess::from);
        let mut entries = BTreeMap::new();
        if let Some(value) = state
            .config
            .sections
            .team_admin_fields
            .editable_team_fields
            .as_ref()
        {
            entries.insert(EDITABLE_FIELDS_SETTING.to_owned(), value.clone());
        }
        Self {
            server: Arc::clone(state),
            audit: stores.as_ref().map(|_routed| Arc::clone(&parts.sink)),
            stores,
            budget,
            access,
            global_model_aliases: state.config.sections.pre_call.model_alias_map.clone(),
            model_cost: Arc::clone(&state.shared.model_cost),
            router_configured: !state.executor.deployments.is_empty(),
            member_defaults: member_defaults(state),
            invalidation: Slot::composed(&state.auth_key_lookup)
                .map(|composed| Arc::clone(&composed.invalidation)),
            inflight: MembershipInflight::default(),
            audit_spawner: Arc::clone(&parts.spawner),
            cipher: state.config.general_settings.cipher.clone(),
            general: GeneralSettingsMap { entries },
            zones: TimeZoneDatabase::from_env(),
        }
    }
}

// the router facts one request's organization move reads: the installed snapshot and the configured alias map
#[cfg_attr(test, mutants::skip)]
pub(super) fn router_view(state: &Arc<ServerState>) -> DeploymentView {
    let mut view = DeploymentView::default();
    let installed = state
        .virtual_key_auth
        .central_ports
        .router
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(router) = installed.as_ref().and_then(|held| held.current()) {
        for spec in &router.router.catalog_snapshot().models {
            view.deployments.push(snapshot_deployment(spec));
        }
    }
    for (name, alias) in &state.config.sections.deployment_catalog.model_group_alias {
        view.model_group_alias.insert(
            name.clone(),
            ModelGroupAlias {
                model: alias.model.clone(),
                hidden: alias.hidden,
            },
        );
    }
    view
}

// one snapshot row as the model checks read it: the access groups and team fields its model_info declares
#[cfg_attr(test, mutants::skip)]
fn snapshot_deployment(spec: &DeploymentSpec) -> Deployment {
    Deployment {
        model_name: spec.model_name.clone(),
        access_groups: declared_access_groups(&spec.model_info),
        team_id: info_text(&spec.model_info, "team_id"),
        team_public_model_name: info_text(&spec.model_info, "team_public_model_name"),
    }
}

#[cfg_attr(test, mutants::skip)]
fn declared_access_groups(info: &JsonObject) -> Vec<String> {
    let Some(Json::List(declared)) = info.get("access_groups") else {
        return Vec::new();
    };
    declared
        .iter()
        .filter_map(as_text)
        .map(str::to_owned)
        .collect()
}

#[cfg_attr(test, mutants::skip)]
fn as_text(value: &Json) -> Option<&str> {
    match value {
        Json::Text(text) => Some(text),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
    }
}

#[cfg_attr(test, mutants::skip)]
fn info_text(info: &JsonObject, field: &str) -> Option<String> {
    match info.get(field) {
        Some(Json::Text(value)) => Some(value.clone()),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_))
        | None => None,
    }
}

// litellm.max_internal_user_budget and default_internal_user_params, as organization_member_add reads them
#[cfg_attr(test, mutants::skip)]
fn member_defaults(state: &Arc<ServerState>) -> MemberDefaults {
    MemberDefaults {
        settings: state.config.sections.member_row_write.clone(),
        params: state
            .config
            .sections
            .auth_user_lookup
            .default_internal_user_params
            .clone(),
    }
}
