mod memberships;
mod services;

use std::sync::{Arc, Mutex};

use betterlite_auth::auth_cache::AuthCache;
use betterlite_auth::auth_end_users::postgres::DatabaseEndUsers;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_team_lookup::lookup::TeamLookup;
use betterlite_auth::auth_user_lookup::lookup::UserLookup;
use betterlite_auth::central_auth_checks::fetch::CentralFetches;
use betterlite_auth::end_user_registry::EndUserRegistry;
use betterlite_auth::spend_counter_batch::scope::SpendCounterScope;
use betterlite_auth::team_budget_admission::sources::DefaultBudgetSource;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::DualCache;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::postgres_store::session::PostgresStore;
use tokio_util::task::TaskTracker;

use super::collaborators;
use super::default_budget::DefaultBudgets;
use super::end_users::ProductionEndUsers;
use super::fetches::{EndUserRows, ProductionFetches};
use super::services::{global_spend, org_lookup, team_lookup};
use super::{CentralPorts, PortsInstall};
use crate::auth::auth_common_checks::ports::CoreMetadata;
use crate::state::ServerState;
use crate::state::end_user_identity::{production_cache, production_end_users, user_lookup};

type GatewayCache = AuthCache<DualCache<LocalMemoryOps>>;

struct BuildParts<'build> {
    state: &'build Arc<ServerState>,
    slot: &'build PortsInstall,
    store: Option<&'build Arc<PostgresStore>>,
    tasks: &'build TaskTracker,
    cache: Arc<GatewayCache>,
    team_lookup: Arc<TeamLookup>,
    org: Arc<OrgLookup>,
    rows: Option<Arc<DatabaseEndUsers>>,
    users: Arc<UserLookup>,
    deadline_seconds: f64,
    max_end_user_budget_id: Option<String>,
}

pub(super) fn build(
    state: &Arc<ServerState>,
    slot: &PortsInstall,
    store: Option<&Arc<PostgresStore>>,
    tasks: &TaskTracker,
) -> Option<CentralPorts> {
    let settings = &state.end_user_identity.validation.settings;
    let cache = production_cache(&settings.cache)?;
    let parts = BuildParts {
        state,
        slot,
        store,
        tasks,
        team_lookup: team_lookup(state, store, &cache, settings, tasks)?,
        org: org_lookup(state, store, &cache, settings.deadline_seconds, tasks),
        rows: store.map(|writer| production_end_users(writer, settings.deadline_seconds, tasks)),
        users: user_lookup(store, &cache, settings, tasks)?,
        deadline_seconds: settings.deadline_seconds,
        max_end_user_budget_id: state.end_user_identity.max_end_user_budget_id.clone(),
        cache,
    };
    Some(central_ports(&parts))
}

fn central_ports(parts: &BuildParts<'_>) -> CentralPorts {
    let defaults = Arc::new(DefaultBudgets {
        rows: parts.rows.clone(),
        cache: Arc::clone(&parts.cache),
        max_end_user_budget_id: parts.max_end_user_budget_id.clone(),
    });
    let member_defaults: Arc<dyn DefaultBudgetSource> = Arc::clone(&defaults);
    let collaborators = collaborators::build(collaborator_parts(parts, member_defaults));
    CentralPorts {
        fetches: fetches(parts),
        org: Arc::clone(&parts.org),
        team_lookup: Arc::clone(&parts.team_lookup),
        end_users: Arc::new(ProductionEndUsers {
            state: Arc::clone(parts.state),
            tasks: parts.tasks.clone(),
            rows: parts.rows.clone(),
        }),
        default_budget: defaults,
        metadata: Arc::new(CoreMetadata),
        counters: Arc::<SpendCounterScope>::clone(&parts.state.virtual_key_auth.counters),
        member_checks: Arc::clone(&collaborators.teams),
        collaborators,
    }
}

fn collaborator_parts<'build>(
    parts: &BuildParts<'build>,
    defaults: Arc<dyn DefaultBudgetSource>,
) -> collaborators::Parts<'build> {
    collaborators::Parts {
        state: parts.state,
        slot: parts.slot,
        store: parts.store,
        cache: Arc::clone(&parts.cache),
        team_lookup: Arc::clone(&parts.team_lookup),
        org: Arc::clone(&parts.org),
        users: Arc::clone(&parts.users),
        memberships: memberships::lookup(
            &parts.cache,
            parts.store,
            parts.deadline_seconds,
            parts.tasks,
        ),
        defaults,
        deadline_seconds: parts.deadline_seconds,
        tasks: parts.tasks,
    }
}

fn fetches(parts: &BuildParts<'_>) -> Arc<dyn CentralFetches> {
    let global_spend = parts
        .store
        .and_then(|writer| global_spend(parts.slot, writer, parts.deadline_seconds, parts.tasks));
    Arc::new(ProductionFetches {
        team_lookup: Arc::clone(&parts.team_lookup),
        users: Some(Arc::clone(&parts.users)),
        org: Arc::clone(&parts.org),
        end_users: EndUserRows {
            rows: parts.rows.clone(),
            cache: Arc::clone(&parts.cache),
            registry: Arc::new(EndUserRegistry::new(
                parts.state.config.sections.end_user_registry.clone(),
            )),
            store: parts.store.cloned(),
            max_end_user_budget_id: parts.max_end_user_budget_id.clone(),
        },
        global_spend,
        max_budget: parts.state.auth_model_budgets.settings.max_budget,
    })
}

pub(super) const fn tracker() -> DbLookupStallTracker<SystemClock> {
    DbLookupStallTracker {
        clock: SystemClock,
        last_hit: Mutex::new(None),
    }
}
