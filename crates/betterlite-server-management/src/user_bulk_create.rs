use std::collections::BTreeMap;
use std::error::Error;

use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::user_fields::Settings;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_logging::prometheus::budget_gauges::gauge::GaugeField;
use betterlite_logging::prometheus_label_projection::prometheus_label_factory::LabelSource;
use betterlite_prometheus::collector_factory::collector::Collector;
use betterlite_server_base::team_access::access::TeamAccess;
use betterlite_server_base::team_access::caller::TeamCaller;
use indexmap::IndexMap;

use crate::bulk_user_write::assignments::assignments_by_team;
use crate::bulk_user_write::contracts::{PreparedUser, RowFailure, TeamWrite};
use crate::bulk_user_write::detach::detach_failed_teams;
use crate::bulk_user_write::error::BulkWriteError;
use crate::bulk_user_write::insert::insert_users;
use crate::bulk_user_write::ports::{
    MemberBudgetResolver, MemberSpendInvalidation, MetadataFold, TeamRosterSession,
    UserTableActions,
};
use crate::bulk_user_write::publish::publish_team_writes;
use crate::bulk_user_write::roster::write_team;
use crate::key_delegation::caller::Caller;
use crate::key_policy_fields::KeyClock;
use crate::user_contracts::bulk_new::{
    BulkNewUserItem, BulkNewUserMeta, BulkNewUserResponse, UserCreateResult,
};

use self::audit::{AuditContext, write_audits};
use self::error::CreateError;
use self::followups::followups;
use self::partition::{PartitionContext, partition_rows};
use self::ports::Collaborators;
use self::preflight::{Preflight, preflight};
use self::preparation::prepare;

pub mod audit;
pub mod error;
pub mod fixtures;
mod followups;
pub mod key;
pub mod partition;
pub mod ports;
mod preflight;
mod preparation;
mod tests;

pub struct Writes<'context, Gauge: Collector> {
    pub users: &'context dyn UserTableActions,
    pub rosters: &'context dyn TeamRosterSession,
    pub budgets: &'context dyn MemberBudgetResolver,
    pub metadata: &'context dyn MetadataFold,
    pub gauge: Option<&'context GaugeField<Gauge>>,
    pub labels: LabelSource<'context>,
    pub invalidation: &'context dyn MemberSpendInvalidation,
}

pub struct Service<'context, B: Collaborators, Gauge: Collector> {
    pub backend: &'context B,
    pub caller: &'context UserAPIKeyAuth,
    pub access: &'context TeamAccess,
    pub settings: &'context Settings,
    pub defaults: Option<&'context DefaultUserParams>,
    pub clock: KeyClock<'context>,
    pub writes: Writes<'context, Gauge>,
    pub audit: AuditContext<'context>,
}

impl<B: Collaborators, Gauge: Collector + Send + Sync> Service<'_, B, Gauge> {
    pub async fn create(
        &self,
        users: &[BulkNewUserItem],
    ) -> Result<BulkNewUserResponse, CreateError<B::Error>> {
        let checked = self.preflight(users).await?;
        let (prepared, mut failures) = prepare(
            self.backend,
            checked.creatable,
            self.settings,
            self.defaults,
        )
        .await;
        failures.extend(checked.failures);
        let (created, insert_failures) = insert_users(
            self.writes.users,
            &prepared,
            self.clock,
            self.writes.metadata,
        )
        .await?;
        failures.extend(insert_failures);
        let writes = self.reconcile(&created, &checked.teams).await?;
        let results = followups(self.backend, self.caller, &created, &writes).await?;
        write_audits(self.backend, &self.audit, &created).await?;
        response(results, failures)
    }

    async fn preflight(
        &self,
        users: &[BulkNewUserItem],
    ) -> Result<Preflight, CreateError<B::Error>> {
        let caller = TeamCaller::try_from(self.caller)?;
        let context = PartitionContext {
            caller: Caller {
                role: caller.user_role,
                is_session_token: false,
                is_ui_session_team_key: false,
            },
            defaults: self.defaults,
            clock: self.clock,
            new_id: &|| self.backend.new_id(),
        };
        let (pending, failures) = partition_rows(users, &context)?;
        let mut checked = preflight(self.backend, pending, &caller, self.access).await?;
        checked.failures.extend(failures);
        Ok(checked)
    }

    async fn reconcile(
        &self,
        created: &[PreparedUser],
        teams: &BTreeMap<String, LiteLLMTeamTable>,
    ) -> Result<IndexMap<String, TeamWrite>, BulkWriteError> {
        let mut writes = IndexMap::new();
        for (team_id, members) in assignments_by_team(created) {
            let team = teams
                .get(&team_id)
                .ok_or_else(|| BulkWriteError::TeamNotFound {
                    team_id: team_id.clone(),
                })?;
            let write = write_team(self.writes.rosters, team, &members, self.writes.budgets).await;
            writes.insert(team_id, write);
        }
        detach_failed_teams(self.writes.users, created, &writes).await?;
        let ordered: Vec<TeamWrite> = writes.values().cloned().collect();
        publish_team_writes(
            &ordered,
            self.writes.gauge,
            self.writes.labels,
            self.writes.invalidation,
        )
        .await;
        Ok(writes)
    }
}

fn response<E>(
    mut results: BTreeMap<usize, UserCreateResult>,
    failures: Vec<RowFailure>,
) -> Result<BulkNewUserResponse, CreateError<E>>
where
    E: Error + 'static,
{
    for failure in failures {
        results.insert(
            failure.index,
            UserCreateResult {
                user_id: failure.user_id,
                user_email: failure.user_email,
                success: false,
                teams: None,
                key: None,
                error: Some(failure.error),
            },
        );
    }
    let data: Vec<UserCreateResult> = results.into_values().collect();
    let total_requested = i64::try_from(data.len())?;
    let created = i64::try_from(data.iter().filter(|row| row.success).count())?;
    let failed = i64::try_from(data.iter().filter(|row| !row.success).count())?;
    Ok(BulkNewUserResponse {
        data,
        meta: BulkNewUserMeta {
            total_requested,
            created,
            failed,
        },
    })
}
