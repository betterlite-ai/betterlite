use std::sync::Arc;

use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::SystemClock as InvalidationClock;
use betterlite_auth::auth_invalidation::transport::PubSubTransport;
use betterlite_auth::auth_pubsub::{endpoint::RedisAuthPubSub, publish::PublishTasks};
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::GatewayTeamCache;
use betterlite_auth::auth_team_lookup::store::DatabaseTeamStore;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_config::types::Config;
use betterlite_db::database_replica::stores::RoutedStores;

use crate::state::central_auth_checks::build::stores::permission_store;
use crate::state::central_auth_checks::build::{GatewayCache, tracker};
use crate::state::end_user_identity::ResolverSettings;
use crate::state::shared::Shared;

// litellm/constants.py: DEFAULT_IN_MEMORY_TTL = int(os.getenv("DEFAULT_IN_MEMORY_TTL", 5))
const DEFAULT_IN_MEMORY_TTL: i32 = 5;
// auth_checks.py's last_db_access_time bound
const CADENCE_MAX_SIZE: usize = 100;

// get_team_object's prisma_client and user_api_key_cache; the cache writes through B734's invalidation over the shared spend counters
pub(crate) fn team_lookup(
    config: &Config,
    shared: &Shared,
    settings: &ResolverSettings,
) -> TeamLookup {
    let tasks = &shared.http.tracker;
    let invalidation = Arc::new(AuthInvalidation {
        auth: Arc::<GatewayCache>::clone(&shared.auth_cache),
        usage: None,
        spend: Arc::<DualCache<LocalMemoryOps>>::clone(&shared.spend_counter_cache),
        transport: Arc::new(PubSubTransport::<RedisAuthPubSub> {
            tasks: PublishTasks::default(),
            endpoint: None,
        }),
        clock: Arc::new(InvalidationClock),
        access_group_ttl: config.sections.auth_invalidation.access_group_ttl,
    });
    // B10363 moves this onto the routed stores; until then shared.db is the writer alone
    let routed = shared.db.clone().map(RoutedStores::writer_only);
    let database = routed.as_ref().map(|stores| TeamDatabase {
        store: Arc::new(DatabaseTeamStore {
            reader: stores.reader.as_ref().clone(),
            writer: stores.writer.as_ref().clone(),
            availability: Arc::clone(&stores.availability),
            default_deadline_seconds: settings.deadline_seconds,
            tracker: Arc::new(tracker()),
            tasks: tasks.clone(),
        }),
        permission_reader: Arc::new(permission_store(stores, settings, tasks, false)),
        permission_writer: Arc::new(permission_store(stores, settings, tasks, true)),
    });
    TeamLookup {
        cache: Arc::new(GatewayTeamCache {
            cache: Arc::clone(&shared.auth_cache),
            invalidation,
        }),
        permission_cache: Arc::<GatewayCache>::clone(&shared.auth_cache),
        database,
        provisioner: None,
        cadence: Arc::new(Cadence::new(CADENCE_MAX_SIZE, Arc::new(WallClock))),
        in_memory_ttl: DEFAULT_IN_MEMORY_TTL,
    }
}
