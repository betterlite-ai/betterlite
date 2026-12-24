use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_key_lookup::jwt::DatabaseJwtMappings;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock as DatabaseClock};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_schema::PrometheusLabelSettings;
use betterlite_prometheus::no_op_metric::NoOpMetric;
use betterlite_server_management::key_events::audit::KeyEventAudit;
use betterlite_server_management::team_member_delete::membership::SinkMembershipAudit;
use betterlite_server_management::team_member_delete::postgres::MEMBER_TX_TIMEOUT;
use tokio_util::task::TaskTracker;

use crate::state::ServerState;
use crate::state::audit_sink;
use crate::state::auth_key_lookup::Slot;
use crate::state::shared::routed_stores;
use crate::team_access::access::TeamAccess;

mod tests;

const TEAM_MEMBERS_METRIC: &str = "litellm_team_members_metric";

pub(crate) struct AuditStack {
    pub key_audit: KeyEventAudit,
    pub membership: SinkMembershipAudit,
}

pub(crate) struct Engine {
    pub store: Option<Arc<PostgresStore>>,
    pub access: Option<TeamAccess>,
    pub jwt: Option<Arc<DatabaseJwtMappings>>,
    pub invalidation: Option<Arc<AuthInvalidation>>,
    pub inflight: MembershipInflight<()>,
    pub audit: Option<AuditStack>,
    pub gauge: GaugeField<NoOpMetric>,
    pub labels: PrometheusLabelSettings,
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
    let audit = store.as_ref().map(|_writer| audit_stack(state));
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
        timeout: MEMBER_TX_TIMEOUT,
    }
}

fn audit_stack(state: &Arc<ServerState>) -> AuditStack {
    let parts = audit_sink::Slot::parts(state);
    AuditStack {
        key_audit: parts.key_audit(),
        membership: SinkMembershipAudit {
            sink: Arc::clone(&parts.sink),
            spawner: Arc::clone(&parts.spawner),
        },
    }
}
