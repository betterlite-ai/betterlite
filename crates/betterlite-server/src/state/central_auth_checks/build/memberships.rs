use std::sync::Arc;

use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_auth::membership_load::index::SharedMembershipIndex;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_auth::membership_load::rows::DatabaseTeamMembership;
use betterlite_auth::team_budget_admission::sources::MembershipSource;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::database_failures::gate::DbLookupStallTracker;
use betterlite_db::database_replica::stores::RoutedStores;
use tokio_util::task::TaskTracker;

type GatewayCache = AuthCache<DualCache<LocalMemoryOps>>;

// B2318's shared membership load over the same auth cache, so the negative entry stays and a known member skips the database
pub(super) fn lookup(
    cache: &Arc<GatewayCache>,
    stores: &RoutedStores,
    deadline_seconds: f64,
    stalls: &Arc<DbLookupStallTracker>,
    tasks: &TaskTracker,
) -> Arc<dyn MembershipSource> {
    let inflight = MembershipInflight::<MembershipLoad>::default();
    Arc::new(MembershipLookup {
        cache: Arc::<GatewayCache>::clone(cache),
        rows: Some(Arc::new(DatabaseTeamMembership {
            writer: Arc::clone(&stores.writer),
            reader: Arc::clone(&stores.reader),
            availability: Arc::clone(&stores.availability),
            default_deadline_seconds: deadline_seconds,
            tracker: Arc::clone(stalls),
            tasks: tasks.clone(),
        })),
        index: Arc::new(SharedMembershipIndex::new(Arc::new(inflight))),
        tasks: tasks.clone(),
    })
}
