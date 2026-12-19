use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_server_base::team_access::access::{OrgRoles, TeamAccess};
use betterlite_server_base::team_access::error::TeamAccessError;

use super::events::EventLog;
use super::fakes::{FakeTeams, FixedHex, MemoryTables, MetadataDefaults, RecordingWrites};
use super::recorders::{FakeAudit, FakeBackfill, FakeInvalidation};
use crate::team_member_budgets::bulk::BulkTeamMemberBudgets;

// the tests never take the organization path, so the lookup answers false
#[derive(Default)]
struct OrgAdmins;

#[async_trait]
impl OrgRoles for OrgAdmins {
    async fn is_org_admin(
        &self,
        _user_id: &str,
        _organization_id: &str,
    ) -> Result<bool, TeamAccessError> {
        Ok(false)
    }
}

pub(crate) struct Fixture {
    pub(crate) log: EventLog,
    pub(crate) teams: FakeTeams,
    pub(crate) tables: MemoryTables,
    pub(crate) writes: RecordingWrites,
    pub(crate) hex: FixedHex,
    pub(crate) defaults: MetadataDefaults,
    pub(crate) backfill: FakeBackfill,
    pub(crate) invalidation: FakeInvalidation,
    pub(crate) audit: FakeAudit,
    access: TeamAccess,
}

pub(crate) fn fixture() -> Fixture {
    let log: EventLog = Arc::new(Mutex::new(Vec::new()));
    Fixture {
        teams: FakeTeams::new(Arc::clone(&log)),
        tables: MemoryTables::new(Arc::clone(&log)),
        writes: RecordingWrites::default(),
        hex: FixedHex("abc123".to_owned()),
        defaults: MetadataDefaults,
        backfill: FakeBackfill::new(Arc::clone(&log)),
        invalidation: FakeInvalidation::new(Arc::clone(&log)),
        audit: FakeAudit::new(Arc::clone(&log)),
        access: TeamAccess {
            org_roles: Arc::new(OrgAdmins),
        },
        log,
    }
}

impl Fixture {
    pub(crate) fn bulk(&self) -> BulkTeamMemberBudgets<'_> {
        BulkTeamMemberBudgets {
            teams: &self.teams,
            access: &self.access,
            transactions: &self.tables,
            invalidation: &self.invalidation,
            audit: &self.audit,
            defaults: &self.defaults,
            litellm_proxy_admin_name: "proxy-admin",
            litellm_changed_by: None,
        }
    }
}
