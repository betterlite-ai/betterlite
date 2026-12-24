use super::readers::{EndUsers, Identity};
use super::teams::lookup;
use super::{Members, ServerWrites, Services};
use crate::routes::{team_member_delete, team_member_writes};
use crate::state::ServerState;
use crate::state::auth_key_lookup::Slot;
use crate::state::central_auth_checks::CentralPorts;
use crate::state::central_auth_checks::build::tracker;
use crate::state::end_user_identity::{production_cache, production_end_users, user_lookup};
use crate::state::shared::routed_stores;
use betterlite_auth::agent_store::cache::ManagementObjectCache;
use betterlite_auth::auth_backend_dispatch::errors;
use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::end_user_registry::EndUserRegistry;
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_auth::membership_load::index::SharedMembershipIndex;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_auth::membership_load::rows::{DatabaseTeamMembership, TeamMembershipRows};
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use std::sync::{Arc, PoisonError};

pub(super) type GatewayCache = AuthCache<DualCache<LocalMemoryOps>>;
pub(crate) struct Built {
    pub services: Arc<Services>,
    pub users: Arc<UserLookup>,
    pub memberships: Arc<MembershipLookup>,
    pub teams: Arc<TeamLookup>,
    pub central: Arc<CentralPorts>,
    pub store: Option<Arc<PostgresStore>>,
    pub cache: Option<Arc<dyn ManagementObjectCache>>,
}

pub(crate) fn build(state: &Arc<ServerState>) -> Result<Built, Box<AuthFailure>> {
    let stores = routed_stores(state);
    let tasks = &state.auth_key_lookup.tasks;
    let settings = &state.end_user_identity.validation.settings;
    let cache = Slot::composed(&state.auth_key_lookup)
        .map(|ports| Arc::clone(&ports.cache))
        .or_else(|| production_cache(&settings.cache))
        .ok_or_else(|| errors::missing("JWT auth cache could not be built"))?;
    let agent_cache: Arc<dyn ManagementObjectCache> = Arc::<GatewayCache>::clone(&cache);
    let users = user_lookup(stores.as_ref(), &cache, settings, tasks)
        .ok_or_else(|| errors::missing("JWT user lookup could not be built"))?;
    let central = state
        .virtual_key_auth
        .central_ports
        .install(state, || stores.clone(), tasks)
        .ok_or_else(|| errors::missing("JWT shared lookups could not be built"))?;
    let inflight = MembershipInflight::<MembershipLoad>::default();
    let memberships = Arc::new(MembershipLookup {
        cache: Arc::<GatewayCache>::clone(&cache),
        rows: membership_rows(state, stores.as_ref()),
        index: Arc::new(SharedMembershipIndex::new(Arc::new(inflight))),
        tasks: tasks.clone(),
    });
    let teams = lookup(state, &central.team_lookup);
    let identity = Identity {
        users: Arc::clone(&users),
        teams: Arc::clone(&teams),
        memberships: Arc::clone(&memberships),
    };
    let services = services(state, stores.as_ref(), cache, identity, &central);
    Ok(Built {
        services,
        users,
        memberships,
        teams,
        central,
        store: stores.map(|routed| routed.writer),
        cache: Some(agent_cache),
    })
}

fn membership_rows(
    state: &ServerState,
    stores: Option<&RoutedStores>,
) -> Option<Arc<dyn TeamMembershipRows>> {
    let tasks = &state.auth_key_lookup.tasks;
    stores.map(|routed| -> Arc<dyn TeamMembershipRows> {
        Arc::new(DatabaseTeamMembership {
            writer: Arc::clone(&routed.writer),
            reader: Arc::clone(&routed.reader),
            availability: Arc::clone(&routed.availability),
            default_deadline_seconds: state.config.sections.database_failures.deadline_seconds,
            tracker: Arc::new(tracker()),
            tasks: tasks.clone(),
        })
    })
}

fn services(
    state: &Arc<ServerState>,
    stores: Option<&RoutedStores>,
    cache: Arc<GatewayCache>,
    identity: Identity,
    central: &CentralPorts,
) -> Arc<Services> {
    let tasks = &state.auth_key_lookup.tasks;
    let settings = &state.end_user_identity.validation.settings;
    let orgs = Arc::clone(&central.org);
    let composed = Arc::new(Services {
        orgs,
        identity: Arc::new(identity),
        end_users: Arc::new(EndUsers {
            rows: stores
                .map(|routed| production_end_users(routed, settings.deadline_seconds, tasks)),
            store: stores.map(|routed| Arc::clone(&routed.writer)),
            cache: Arc::clone(&cache),
            registry: EndUserRegistry::new(settings.registry.clone()),
            max_budget: state.auth_end_users.max_end_user_budget_id.clone(),
        }),
        writes: Arc::new(ServerWrites {
            members: Arc::new(Members {
                add: team_member_writes::enrollment(state).0,
                remove: team_member_delete::engine::build(state),
            }),
            store: stores.map(|routed| Arc::clone(&routed.writer)),
        }),
        cache,
        database_connected: stores.is_some(),
    });
    let mut installed = state
        .jwt_provisioning
        .services
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    Arc::clone(installed.get_or_insert(composed))
}
