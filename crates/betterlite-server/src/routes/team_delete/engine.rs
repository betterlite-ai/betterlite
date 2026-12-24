use crate::state::ServerState;
use crate::state::audit_sink;
use crate::state::auth_key_lookup::Slot;
use crate::state::shared::routed_stores;
use crate::team_access::access::TeamAccess;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_prometheus::no_op_metric::NoOpMetric;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_server_management::model_reconcile_lock::ModelReconcileLock;
use betterlite_server_management::model_team_assignment::types::ModelEviction;
use betterlite_server_management::team_delete::audit::SinkTeamDeleteAudit;
use betterlite_server_management::team_member_delete::postgres::MEMBER_TX_TIMEOUT;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::task::TaskTracker;
const TEAM_MEMBERS_METRIC: &str = "litellm_team_members_metric";
pub(crate) struct Engine {
    pub store: Option<Arc<PostgresStore>>,
    pub access: Option<TeamAccess>,
    pub jwt: Option<Arc<DatabaseJwtMappings>>,
    pub invalidation: Option<Arc<AuthInvalidation>>,
    pub inflight: MembershipInflight<()>,
    pub audit: Option<Arc<SinkTeamDeleteAudit>>,
    pub gauge: GaugeField<NoOpMetric>,
    pub labels: PrometheusLabelSettings,
    pub reconcile_lock: ModelReconcileLock,
    pub eviction: Arc<dyn ModelEviction>,
    pub usage_redis: Option<Arc<RedisCache>>,
    pub timeout: Duration,
}
#[must_use]
pub(crate) fn build(state: &Arc<ServerState>) -> Engine {
    let stores = routed_stores(state);
    let store = stores.as_ref().map(|routed| Arc::clone(&routed.writer));
    let deadline = state.config.sections.database_failures.deadline_seconds;
    let jwt = stores.map(|routed| {
        Arc::new(DatabaseJwtMappings {
            stores: routed,
            default_deadline_seconds: deadline,
            tracker: Arc::new(DbLookupStallTracker {
                clock: DatabaseClock,
                last_hit: Mutex::new(None),
            }),
            tasks: TaskTracker::new(),
        })
    });
    let access = state
        .auth_key_validation
        .user_lookup(state, None)
        .map(TeamAccess::from);
    let audit = store.as_ref().map(|_writer| team_audit(state));
    Engine {
        store,
        access,
        jwt,
        invalidation: Slot::composed(&state.auth_key_lookup)
            .map(|composed| Arc::clone(&composed.invalidation)),
        inflight: MembershipInflight::default(),
        audit,
        gauge: GaugeField {
            metric_name: TEAM_MEMBERS_METRIC,
            supported_labels: vec!["team".to_owned(), "team_alias".to_owned()],
            collector: NoOpMetric,
        },
        labels: PrometheusLabelSettings::with_defaults(),
        reconcile_lock: state.shared.model_reconcile_lock.clone(),
        eviction: Arc::clone(&state.shared.model_sync.eviction),
        usage_redis: state.shared.redis.usage.clone(),
        timeout: MEMBER_TX_TIMEOUT,
    }
}
fn team_audit(state: &Arc<ServerState>) -> Arc<SinkTeamDeleteAudit> {
    let parts = audit_sink::Slot::parts(state);
    Arc::new(SinkTeamDeleteAudit {
        sink: Arc::clone(&parts.sink),
        spawner: Arc::clone(&parts.spawner),
        key_audit: parts.key_audit(),
    })
}
