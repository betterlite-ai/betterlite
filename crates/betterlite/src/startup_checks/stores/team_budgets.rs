use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::{self, Display, Formatter};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_cached_sessions::master::is_valid;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_invalidation::clock::InvalidationClock;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_user_lookup::ports::PortError;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_repository::table::TokenValue;
use betterlite_db::table_ops::columns::TeamColumn;
use betterlite_db::team_repository::repository::{TeamDatabase, TeamRepository};
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::member::Member;
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::team_access::access::{TeamAccess, TeamRole};
use betterlite_server_base::team_access::caller::TeamCaller;
use betterlite_server_base::team_access::error::TeamAccessError;
use betterlite_server_management::team_limits::write::write_team_update;
use betterlite_server_management::team_member_budgets::input::TEAM_MEMBER_BUDGET_ID;
use betterlite_server_management::team_member_budgets::ports::BudgetIdGenerator;
use betterlite_server_management::team_member_budgets::pure::{
    create_duration, generated_budget_id,
};
use betterlite_server_management::team_org_move::eviction::{
    MembershipCacheEviction,
    // ast-grep-ignore: no-long-names
    evict_created_membership_caches,
};
use betterlite_server_management::team_org_move::validate::member_user_ids;
use betterlite_server_management::team_update::error::TeamUpdateError;
use betterlite_server_management::team_update::steps::backfill_member_budget_rows;
use jiff::tz::TimeZoneDatabase;
use rust_decimal::Decimal;
use secrecy::SecretString;

use crate::deployment_sync::ports::DatabaseHandle;
use crate::startup_checks::stores::deadline::within_deadline;
use crate::startup_checks::stores::team_budget_rows::BudgetRows;
use crate::startup_checks::team_budgets::TeamMemberBudgetUpdater;

#[derive(Debug)]
pub(super) struct TeamUpdateFailure {
    inner: TeamUpdateError,
}

impl TeamUpdateFailure {
    pub(super) const fn new(inner: TeamUpdateError) -> Self {
        Self { inner }
    }
}

impl Display for TeamUpdateFailure {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.inner.message())
    }
}

impl Error for TeamUpdateFailure {}

struct TeamMembershipEviction<'deps> {
    invalidation: &'deps AuthInvalidation,
    inflight: &'deps MembershipInflight<MembershipLoad>,
}

#[async_trait]
impl MembershipCacheEviction for TeamMembershipEviction<'_> {
    async fn evict_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), InvalidationError> {
        self.invalidation
            .invalidate_team_member_spend(self.inflight, user_id, team_id, None)
            .await
    }
}

pub struct DatabaseTeamBudgets {
    pub database: DatabaseHandle,
    pub reset: BudgetResetSettings,
    pub zones: TimeZoneDatabase,
    pub clock: Arc<dyn InvalidationClock>,
    pub ids: Arc<dyn BudgetIdGenerator>,
    pub access: Arc<TeamAccess>,
    pub caller: TeamCaller,
    pub expected_admin_token: SecretString,
    pub invalidation: Arc<AuthInvalidation>,
    pub inflight: Arc<MembershipInflight<MembershipLoad>>,
    pub deadline_seconds: f64,
}

fn existing_budget_id(metadata: Option<&BTreeMap<String, JsonData>>) -> Option<&str> {
    let stored = metadata?;
    match stored.get(TEAM_MEMBER_BUDGET_ID) {
        Some(JsonData::String(budget_id)) => Some(budget_id.as_str()),
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::Array(_)
            | JsonData::Object(_),
        )
        | None => None,
    }
}

impl DatabaseTeamBudgets {
    async fn load_authorized_team(&self, team_id: &str) -> Result<LiteLLMTeamTable, PortError> {
        let store = self.database.store.as_ref();
        let database = TeamDatabase {
            db: store,
            writer_db: store,
        };
        let deadline_seconds = self.deadline_seconds;
        let loaded = within_deadline("team budget find team", deadline_seconds, async move {
            TeamRepository {
                database,
                use_writer: true,
            }
            .find_by_id(team_id)
            .await
            .map_err(PortError::from_error)
        })
        .await
        .map_err(PortError::from_error)?;
        let Some(team) = loaded? else {
            if self.caller.user_role != Some(UserRole::ProxyAdmin) {
                return Err(PortError::from_error(TeamAccessError::Denied));
            }
            return Err(PortError::new(&format!(
                "Team not found, passed team_id={team_id}"
            )));
        };
        let role = within_deadline(
            "team budget authorization",
            deadline_seconds,
            self.access.strongest_role(&self.caller, &team.fields.base),
        )
        .await
        .map_err(PortError::from_error)?
        .map_err(PortError::from_error)?;
        match role {
            Some(TeamRole::ProxyAdmin | TeamRole::OrgAdmin) => Ok(team),
            Some(TeamRole::TeamAdmin) | None => Err(PortError::from_error(TeamAccessError::Denied)),
        }
    }

    fn rows(&self) -> BudgetRows<'_> {
        let actor = match self.caller.user_id.as_deref() {
            Some(user_id) if !user_id.is_empty() => user_id,
            Some(_) | None => LITELLM_PROXY_ADMIN_NAME,
        };
        BudgetRows {
            database: &self.database,
            reset: &self.reset,
            zones: &self.zones,
            now: self.clock.now(),
            actor,
            deadline_seconds: self.deadline_seconds,
        }
    }

    async fn sync_memberships(
        &self,
        team_id: &str,
        roster: &[Member],
        budget_id: &str,
    ) -> Result<(), PortError> {
        if roster.is_empty() {
            return Ok(());
        }
        let deadline_seconds = self.deadline_seconds;
        within_deadline(
            "team budget backfill memberships",
            deadline_seconds,
            backfill_member_budget_rows(&self.database.store, team_id, roster, budget_id),
        )
        .await
        .map_err(PortError::from_error)?
        .map_err(TeamUpdateFailure::new)
        .map_err(PortError::from_error)?;
        let user_ids = member_user_ids(roster);
        if user_ids.is_empty() {
            return Ok(());
        }
        let eviction = TeamMembershipEviction {
            invalidation: self.invalidation.as_ref(),
            inflight: self.inflight.as_ref(),
        };
        within_deadline(
            "team budget evict memberships",
            deadline_seconds,
            // ast-grep-ignore: no-long-names
            evict_created_membership_caches(&user_ids, team_id, &eviction),
        )
        .await
        .map_err(PortError::from_error)?
        .map_err(PortError::from_error)
    }

    async fn publish_budget(
        &self,
        team_id: &str,
        metadata: BTreeMap<String, JsonData>,
    ) -> Result<(), PortError> {
        let mut data = BTreeMap::new();
        data.insert(
            TeamColumn::Metadata,
            TokenValue::Json(JsonData::Object(metadata)),
        );
        let store = self.database.store.as_ref();
        let now = self.clock.now();
        let deadline_seconds = self.deadline_seconds;
        let written = within_deadline(
            "team budget metadata write",
            deadline_seconds,
            write_team_update(store, team_id, &data, None, now),
        )
        .await
        .map_err(PortError::from_error)?
        .map_err(PortError::from_error)?;
        let Some(team) = written else {
            return Err(PortError::new("Team doesn't exist. Got=None"));
        };
        let mut cached = LiteLLMTeamTableCachedObj {
            team,
            last_refreshed_at: None,
        };
        within_deadline(
            "team budget cache refresh",
            deadline_seconds,
            self.invalidation.cache_team_object(team_id, &mut cached),
        )
        .await
        .map_err(PortError::from_error)?
        .map_err(PortError::from_error)
    }
}

#[async_trait]
impl TeamMemberBudgetUpdater for DatabaseTeamBudgets {
    async fn update_member_budget(
        &self,
        team_id: &str,
        max_budget_in_team: Option<Decimal>,
        admin_token: &SecretString,
    ) -> Result<(), PortError> {
        if !is_valid(admin_token, Some(&self.expected_admin_token)) {
            return Err(PortError::from_error(TeamAccessError::Denied));
        }
        let mut team = self.load_authorized_team(team_id).await?;
        let Some(amount) = max_budget_in_team else {
            let existing = existing_budget_id(team.fields.base.metadata.as_ref());
            let Some(budget_id) = existing else {
                return Ok(());
            };
            return self.rows().update(budget_id, None).await;
        };
        if let Some(budget_id) = existing_budget_id(team.fields.base.metadata.as_ref()) {
            self.rows().update(budget_id, Some(amount)).await?;
            if !budget_id.is_empty() {
                let roster = &team.fields.base.members_with_roles;
                self.sync_memberships(team_id, roster, budget_id).await?;
            }
            let metadata = team.fields.base.metadata.take().unwrap_or_default();
            return self.publish_budget(team_id, metadata).await;
        }
        let hex = self.ids.hex();
        let created = generated_budget_id(team.fields.base.team_alias.as_deref(), &hex);
        let duration = create_duration(team.fields.base.budget_duration.as_deref(), None, false);
        self.rows()
            .create(&created, amount, duration.as_deref())
            .await?;
        let roster = &team.fields.base.members_with_roles;
        self.sync_memberships(team_id, roster, &created).await?;
        let mut metadata = team.fields.base.metadata.take().unwrap_or_default();
        metadata.insert(TEAM_MEMBER_BUDGET_ID.to_owned(), JsonData::String(created));
        self.publish_budget(team_id, metadata).await
    }
}
