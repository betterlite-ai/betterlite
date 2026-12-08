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
    MembershipRead, MembershipRowsFake, NoMembershipCache, NoOrgCache, NoPermissionStore,
    NoPermissions, NoTeamCache, ObjectRead, OrgStoreFake, TeamRead, TeamStoreFake,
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
        read: team_read(scenario.failure),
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
        read: membership_read(scenario.failure),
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
    let store: Arc<dyn OrgStore> = Arc::new(OrgStoreFake {
        organization: rows.organization.clone(),
        project: rows.project.clone(),
        read: object_read(scenario.failure),
    });
    let cache: Arc<dyn OrgCache> = Arc::new(NoOrgCache);
    OrgLookup {
        store: scenario.database.then_some(store),
        cache,
        in_memory_ttl: 60.0_f64,
    }
}

const fn team_read(failure: FailureInput) -> TeamRead {
    match failure {
        FailureInput::TeamNotFound => TeamRead::NotFound,
        FailureInput::TeamUnavailable => TeamRead::Unavailable,
        FailureInput::None
        | FailureInput::Membership
        | FailureInput::Organization
        | FailureInput::Project
        | FailureInput::Pending => TeamRead::Found,
    }
}

const fn membership_read(failure: FailureInput) -> MembershipRead {
    match failure {
        FailureInput::Membership => MembershipRead::Failed,
        FailureInput::Pending => MembershipRead::Pending,
        FailureInput::None
        | FailureInput::TeamNotFound
        | FailureInput::TeamUnavailable
        | FailureInput::Organization
        | FailureInput::Project => MembershipRead::Found,
    }
}

const fn object_read(failure: FailureInput) -> ObjectRead {
    match failure {
        FailureInput::Organization => ObjectRead::Organization,
        FailureInput::Project => ObjectRead::Project,
        FailureInput::None
        | FailureInput::TeamNotFound
        | FailureInput::TeamUnavailable
        | FailureInput::Membership
        | FailureInput::Pending => ObjectRead::Found,
    }
}
