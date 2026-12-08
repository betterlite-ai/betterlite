use std::sync::Arc;

use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_org_lookup::organization::OrgLookup;
use betterlite_auth::auth_org_lookup::ports::{OrgCache, OrgStore};
use betterlite_auth::auth_prefetch::permission::lookup::ObjectPermissionCache;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{TeamCache, TeamStore};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_auth::membership_load::cache::MembershipCache;
use betterlite_auth::membership_load::index::SharedMembershipIndex;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_auth::membership_load::rows::TeamMembershipRows;
use tokio_util::task::TaskTracker;

use crate::auto_router_access::fixtures::wiring::{
    MembershipRowsFake, NoMembershipCache, NoOrgCache, NoPermissionStore, NoPermissions,
    NoTeamCache, OrgStoreFake, TeamStoreFake,
};

use super::input::{FailureInput, Scenario};
use super::run::Rows;

pub(super) struct World {
    pub(super) teams: TeamLookup,
    pub(super) memberships: MembershipLookup,
    pub(super) organizations: OrgLookup,
}

// the three lookups the entry reaches through the proxy, built over the fakes that answer its rows
pub(super) fn world(scenario: &Scenario, rows: &Rows) -> World {
    let teams = team_lookup(scenario, rows);
    let memberships = membership_lookup(scenario, rows);
    let organizations = organization_lookup(scenario, rows);
    World {
        teams,
        memberships,
        organizations,
    }
}

fn team_lookup(scenario: &Scenario, rows: &Rows) -> TeamLookup {
    let store: Arc<dyn TeamStore> = Arc::new(TeamStoreFake {
        row: Some(rows.team.clone()),
        missing: matches!(scenario.failure, FailureInput::TeamNotFound),
        unavailable: matches!(scenario.failure, FailureInput::TeamUnavailable),
    });
    let database = scenario.database.then(|| TeamDatabase {
        store,
        permission_reader: Arc::new(NoPermissionStore),
        permission_writer: Arc::new(NoPermissionStore),
    });
    let cache: Arc<dyn TeamCache> = Arc::new(NoTeamCache);
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::new(NoPermissions);
    TeamLookup {
        cache,
        permission_cache,
        database,
        provisioner: None,
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        in_memory_ttl: 60_i32,
    }
}

fn membership_lookup(scenario: &Scenario, rows: &Rows) -> MembershipLookup {
    let port: Arc<dyn TeamMembershipRows> = Arc::new(MembershipRowsFake {
        row: rows.membership.clone(),
        failed: matches!(scenario.failure, FailureInput::Membership),
        pending: matches!(scenario.failure, FailureInput::Pending),
    });
    let cache: Arc<dyn MembershipCache> = Arc::new(NoMembershipCache);
    let index = Arc::new(SharedMembershipIndex::new(Arc::new(MembershipInflight::<
        MembershipLoad,
    >::default())));
    MembershipLookup {
        cache,
        rows: scenario.database.then_some(port),
        index,
        tasks: TaskTracker::new(),
    }
}

fn organization_lookup(scenario: &Scenario, rows: &Rows) -> OrgLookup {
    let cache: Arc<dyn OrgCache> = Arc::new(NoOrgCache);
    let port: Arc<dyn OrgStore> = Arc::new(OrgStoreFake {
        organization: rows.organization.clone(),
        project: rows.project.clone(),
        organization_failed: matches!(scenario.failure, FailureInput::Organization),
        project_failed: matches!(scenario.failure, FailureInput::Project),
    });
    let store = scenario.database.then_some(port);
    let in_memory_ttl = 60.0_f64;
    OrgLookup {
        store,
        cache,
        in_memory_ttl,
    }
}
