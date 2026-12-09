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
use betterlite_auth::auth_pubsub::endpoint::RedisAuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings, MAX_REDIS_BATCH_CACHE_SIZE};
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::member_row_write::Settings;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::team_admin_fields::EDITABLE_FIELDS_SETTING;
use betterlite_config::sections::team_state::AvailableTeams;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_prometheus::no_op_metric::NoOpMetric;
use betterlite_server_base::audit_events::callbacks::{
    AuditCallbackDispatcher, AuditCallbackError, AuditCallbackRegistry, AuditLogCallback,
    AuditTaskSpawner, TrackerSpawner,
};
use betterlite_server_base::audit_events::settings::{AuditSettings, ConfiguredAuditSettings};
use betterlite_server_base::audit_events::sink::{AuditEventSink, SystemAuditClock};
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_management::audit::repository::PostgresAuditLogRepository;
use betterlite_server_management::team_fields::rows::GeneralSettingsMap;
use betterlite_server_management::team_member_delete::membership::SinkMembershipAudit;
use betterlite_server_management::team_member_writes::audit::SinkCreatedUserAudit;
use jiff::tz::TimeZoneDatabase;
use tokio_util::task::TaskTracker;
use uuid::Uuid;

use crate::app::spend::cli_writer_store;
use crate::state::ServerState;

// betterlite-cache's MEMORY_MAX_SIZE_PER_ITEM_KIB, which is crate-private there
const CACHE_MAX_SIZE_PER_ITEM_KIB: i64 = 1024;
const TEAM_MEMBERS_METRIC: &str = "litellm_team_members_metric";

type CacheClock = Arc<dyn Fn() -> f64 + Send + Sync>;

pub(super) struct AuditStack {
    pub created: SinkCreatedUserAudit,
    pub membership: SinkMembershipAudit,
}

// The collaborators a call cannot run without; a server missing one answers 500.
pub(super) struct RouteDeps<'engine> {
    pub access: &'engine TeamAccess,
    pub invalidation: &'engine AuthInvalidation,
    pub audit: &'engine AuditStack,
}

impl Engine {
    pub(super) fn deps(&self) -> Option<RouteDeps<'_>> {
        Some(RouteDeps {
            access: self.access.as_ref()?,
            invalidation: self.invalidation.as_ref()?,
            audit: self.audit.as_ref()?,
        })
    }
}

// Everything both member writes read, built once when the router mounts.
pub(super) struct Engine {
    pub store: Option<Arc<PostgresStore>>,
    pub access: Option<TeamAccess>,
    pub invalidation: Option<AuthInvalidation>,
    pub inflight: MembershipInflight<()>,
    pub audit: Option<AuditStack>,
    pub gauge: GaugeField<NoOpMetric>,
    pub labels: PrometheusLabelSettings,
    pub settings: Settings,
    pub params: Option<DefaultUserParams>,
    pub reset: BudgetResetSettings,
    pub general_settings: GeneralSettingsMap,
    pub available_teams: AvailableTeams,
    pub availability: Availability,
    pub database: TimeZoneDatabase,
    pub deadline_seconds: f64,
}

#[must_use]
pub(super) fn build(state: &Arc<ServerState>) -> Engine {
    let store = cli_writer_store(state);
    Engine {
        access: state
            .auth_key_validation
            .user_lookup(state, None)
            .map(TeamAccess::from),
        invalidation: local_invalidation(state),
        inflight: MembershipInflight::default(),
        audit: store.as_ref().map(|writer| audit_stack(state, writer)),
        gauge: team_members_gauge(),
        labels: PrometheusLabelSettings::with_defaults(),
        settings: state.config.sections.member_row_write.clone(),
        params: state
            .config
            .sections
            .auth_user_lookup
            .default_internal_user_params
            .clone(),
        reset: state.config.sections.budget_reset.clone(),
        general_settings: GeneralSettingsMap {
            entries: general_settings_entries(state),
        },
        available_teams: state.config.sections.team_state.available_teams.clone(),
        availability: Availability::default(),
        database: TimeZoneDatabase::from_env(),
        deadline_seconds: state.config.sections.database_failures.deadline_seconds,
        store,
    }
}

fn general_settings_entries(state: &Arc<ServerState>) -> BTreeMap<String, JsonValue> {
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
    entries
}

fn team_members_gauge() -> GaugeField<NoOpMetric> {
    GaugeField {
        metric_name: TEAM_MEMBERS_METRIC,
        supported_labels: vec![String::from("team"), String::from("team_alias")],
        collector: NoOpMetric,
    }
}

fn cache_clock() -> CacheClock {
    Arc::new(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0.0_f64, |elapsed| elapsed.as_secs_f64())
    })
}

fn dual_settings(state: &Arc<ServerState>) -> DualCacheSettings {
    let settings = &state.config.sections.auth_cache;
    DualCacheSettings {
        default_in_memory_ttl: Some(settings.gateway_memory_ttl),
        default_redis_ttl: settings.gateway_redis_ttl,
        batch_cache_expiry: None,
        max_redis_batch_cache_size: MAX_REDIS_BATCH_CACHE_SIZE,
        redis_delete_chunk_size: MAX_REDIS_BATCH_CACHE_SIZE,
    }
}

// the server has no shared cache assembly yet, so the endpoints evict the local tiers they install here
fn local_invalidation(state: &Arc<ServerState>) -> Option<AuthInvalidation> {
    let settings = &state.config.sections.auth_cache;
    let ordinary = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let key_objects = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, cache_clock()).ok()?;
    let dual = dual_settings(state);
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

fn audit_stack(state: &Arc<ServerState>, store: &Arc<PostgresStore>) -> AuditStack {
    let settings: Arc<dyn AuditSettings> = Arc::new(ConfiguredAuditSettings {
        config: state.config.sections.audit_events.clone(),
        callbacks: Vec::new(),
    });
    let spawner: Arc<dyn AuditTaskSpawner> = Arc::new(TrackerSpawner {
        tasks: TaskTracker::new(),
    });
    let new_id: Arc<dyn Fn() -> String + Send + Sync> = Arc::new(|| Uuid::new_v4().to_string());
    let sink = Arc::new(AuditEventSink {
        settings,
        callbacks: Arc::new(AuditCallbackDispatcher::new(
            Arc::new(NoCallbacks),
            Arc::clone(&spawner),
        )),
        repository: Arc::new(PostgresAuditLogRepository {
            store: store.as_ref().clone(),
        }),
        clock: Arc::new(SystemAuditClock),
        new_id,
    });
    AuditStack {
        created: SinkCreatedUserAudit {
            sink: Arc::clone(&sink),
            spawner: Arc::clone(&spawner),
        },
        membership: SinkMembershipAudit { sink, spawner },
    }
}
