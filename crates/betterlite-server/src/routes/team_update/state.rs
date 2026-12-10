use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_model_patterns::view::{Deployment, DeploymentView, ModelGroupAlias};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::team_admin_fields::EDITABLE_FIELDS_SETTING;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_secrets::secret_codec::CipherSettings;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackRegistry, AuditLogCallback,
    AuditTaskSpawner, TrackerSpawner,
};
use betterlite_server_base::audit_events::settings::{AuditSettings, ConfiguredAuditSettings};
use betterlite_server_base::audit_events::sink::{AuditEventSink, SystemAuditClock};
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::organization_members::service::MemberDefaults;
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;
use betterlite_server_spend::budget_api::postgres::PostgresBudgetStore;
use betterlite_server_spend::budget_api::store::BudgetStore;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;

// The collaborators one /team/update request reads, resolved once when the router is built.
pub(crate) struct TeamUpdateRouteState {
    pub(super) server: Arc<ServerState>,
    pub(super) store: Option<Arc<PostgresStore>>,
    pub(super) budget: Option<Arc<dyn BudgetStore>>,
    pub(super) access: Option<TeamAccess>,
    pub(super) global_model_aliases: BTreeMap<String, String>,
    pub(super) catalog: Arc<ModelCatalog>,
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
        let store = cli_writer_store(state);
        let budget = store.as_ref().map(|writer| -> Arc<dyn BudgetStore> {
            Arc::new(PostgresBudgetStore::new(Arc::clone(writer)))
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
            audit: store.as_ref().map(|writer| team_audit(writer, state)),
            store,
            budget,
            access,
            global_model_aliases: state.config.sections.pre_call.model_alias_map.clone(),
            catalog: Arc::clone(&state.shared.bundled_catalog),
            router_configured: !state.executor.deployments.is_empty(),
            member_defaults: member_defaults(state),
            invalidation: Slot::composed(&state.auth_key_lookup)
                .map(|composed| Arc::clone(&composed.invalidation)),
            inflight: MembershipInflight::default(),
            audit_spawner: Arc::new(TrackerSpawner {
                tasks: TaskTracker::new(),
            }),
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

struct NoCallbacks;

#[cfg_attr(test, mutants::skip)]
impl AuditCallbackRegistry for NoCallbacks {
    fn resolve(&self, _name: &str) -> Option<Arc<dyn AuditLogCallback>> {
        None
    }

    fn build_dedicated_s3_logger(
        &self,
        _params: &JsonValue,
    ) -> Result<Arc<dyn AuditLogCallback>, AuditCallbackError> {
        Err(AuditCallbackError::Failed)
    }
}

#[cfg_attr(test, mutants::skip)]
fn team_audit(store: &Arc<PostgresStore>, state: &Arc<ServerState>) -> Arc<AuditEventSink> {
    let settings: Arc<dyn AuditSettings> = Arc::new(ConfiguredAuditSettings {
        config: state.config.sections.audit_events.clone(),
        callbacks: Vec::new(),
    });
    let spawner: Arc<dyn AuditTaskSpawner> = Arc::new(TrackerSpawner {
        tasks: TaskTracker::new(),
    });
    Arc::new(AuditEventSink {
        settings,
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(NoCallbacks),
            Arc::clone(&spawner),
        )),
        repository: Arc::new(PostgresAuditLogRepository {
            store: store.as_ref().clone(),
        }),
        clock: Arc::new(SystemAuditClock),
        new_id: Arc::new(|| Uuid::new_v4().to_string()),
    })
}
