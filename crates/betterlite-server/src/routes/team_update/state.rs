use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use betterlite_auth::auth_cache::gateway_cache;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::ports::{
    AuthInvalidationCache, SpendCounterCache, UsageInvalidationCache,
};
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_model_patterns::view::{
    Deployment, DeploymentView, ModelAccessView, ModelGroupAlias,
};
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::team_admin_fields::EDITABLE_FIELDS_SETTING;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::catalog::ModelCatalog;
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

const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;

type CacheClock = Arc<dyn Fn() -> f64 + Send + Sync>;

// The collaborators one /team/update request reads, resolved once when the router is built.
pub(crate) struct TeamUpdateRouteState {
    pub(super) server: Arc<ServerState>,
    pub(super) store: Option<Arc<PostgresStore>>,
    pub(super) budget: Option<Arc<dyn BudgetStore>>,
    pub(super) access: Option<TeamAccess>,
    pub(super) view: Arc<dyn ModelAccessView>,
    pub(super) global_model_aliases: BTreeMap<String, String>,
    pub(super) catalog: Arc<ModelCatalog>,
    pub(super) router_configured: bool,
    pub(super) member_defaults: MemberDefaults,
    pub(super) invalidation: Option<AuthInvalidation>,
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
            view: router_view(state),
            global_model_aliases: state.config.sections.pre_call.model_alias_map.clone(),
            catalog: Arc::clone(&state.shared.bundled_catalog),
            router_configured: !state.executor.deployments.is_empty(),
            member_defaults: member_defaults(state),
            invalidation: local_invalidation(state),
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

// the router facts an organization move's model check reads, as organization_create builds them
#[cfg_attr(test, mutants::skip)]
fn router_view(state: &Arc<ServerState>) -> Arc<dyn ModelAccessView> {
    let mut view = DeploymentView::default();
    for deployment in &state.executor.deployments {
        view.deployments.push(Deployment {
            model_name: deployment.model_group.clone(),
            access_groups: Vec::new(),
            team_id: None,
            team_public_model_name: None,
        });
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
    Arc::new(view)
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

#[cfg_attr(test, mutants::skip)]
fn cache_clock() -> CacheClock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    })
}

// The same in-process cache team_delete builds until B862 wires the server-wide writer.
#[cfg_attr(test, mutants::skip)]
fn local_invalidation(state: &Arc<ServerState>) -> Option<AuthInvalidation> {
    let settings = &state.config.sections.auth_cache;
    let ordinary = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let key_objects = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let dual = DualCacheSettings {
        default_in_memory_ttl: Some(settings.gateway_memory_ttl),
        default_redis_ttl: settings.gateway_redis_ttl,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    };
    let cache = gateway_cache(
        Arc::new(ordinary),
        Arc::new(key_objects),
        None,
        dual,
        settings.management_object_ttl,
    );
    let auth: Arc<dyn AuthInvalidationCache> = Arc::new(cache);
    let counter_memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let counters = Arc::new(DualCache::new(Arc::new(counter_memory), None, dual));
    let cloned_counters = Arc::clone(&counters);
    let usage: Arc<dyn UsageInvalidationCache> = cloned_counters;
    let spend: Arc<dyn SpendCounterCache> = counters;
    Some(AuthInvalidation {
        auth,
        usage: Some(usage),
        spend,
        transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
            tasks: PublishTasks::default(),
            endpoint: None,
        }),
        clock: Arc::new(InvalidationClock),
        access_group_ttl: settings.management_object_ttl,
    })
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
