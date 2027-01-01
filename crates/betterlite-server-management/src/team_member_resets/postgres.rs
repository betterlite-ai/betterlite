use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError,
};
use betterlite_auth::auth_prefetch::permission::store::{BoundedPermissionStore, PermissionTable};
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::auth_team_lookup::error::TeamLookupError;
use betterlite_auth::auth_team_lookup::lookup::{
    TeamDatabase, TeamLookup, TeamRequest, TeamSource,
};
use betterlite_auth::auth_team_lookup::ports::{TeamCache, TeamCacheError};
use betterlite_auth::auth_team_lookup::store::DatabaseTeamStore;
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::membership_load::rows::{MembershipFilter, listed};
use betterlite_db::budget_permission_rows::LiteLLMObjectPermissionTable;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use rust_decimal::Decimal;
use tokio_postgres::types::ToSql;
use tokio_util::task::TaskTracker;

use super::error::ResetDatabaseError;
use super::ports::{ResetMembershipDb, ResetTeams};

const SPEND_SQL: &str = "UPDATE \"LiteLLM_TeamMembership\" SET \"spend\" = $3::numeric::double precision WHERE \"user_id\" = $1 AND \"team_id\" = $2";
const BUDGET_SQL: &str = "UPDATE \"LiteLLM_TeamMembership\" SET \"budget_id\" = $3 WHERE \"user_id\" = $1 AND \"team_id\" = $2";
const BUDGET_EXISTS_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM \"LiteLLM_BudgetTable\" WHERE \"budget_id\" = $1)";
const NO_LIMIT: Option<i64> = None;
// B737's cadence bound and the throttle window the writer read always passes
const CADENCE_MAX_SIZE: usize = 100;
const NO_THROTTLE: i32 = 0;

type MemberLookup = Result<Option<LiteLLMTeamMembership>, ResetDatabaseError>;
type WriteResult = Result<(), ResetDatabaseError>;

// The production membership table and the budget row on the writer, and B737's writer team read over the routed stores.
pub struct PostgresMemberResets {
    store: Arc<PostgresStore>,
    teams: TeamLookup,
}

impl PostgresMemberResets {
    #[must_use]
    pub fn new(stores: &RoutedStores, deadline_seconds: f64, tasks: TaskTracker) -> Self {
        let tracker = Arc::new(DbLookupStallTracker {
            clock: SystemClock,
            last_hit: Mutex::new(None),
        });
        let database_store = DatabaseTeamStore {
            reader: stores.reader.as_ref().clone(),
            writer: stores.writer.as_ref().clone(),
            availability: Arc::clone(&stores.availability),
            default_deadline_seconds: deadline_seconds,
            tracker: Arc::clone(&tracker),
            tasks: tasks.clone(),
        };
        let permission = permission_store(stores, deadline_seconds, tracker, tasks);
        let teams = TeamLookup {
            cache: Arc::new(NoTeamCache),
            permission_cache: Arc::new(NoPermissionCache),
            database: Some(TeamDatabase {
                store: Arc::new(database_store),
                permission_reader: Arc::<BoundedPermissionStore<PermissionTable>>::clone(
                    &permission,
                ),
                permission_writer: permission,
            }),
            provisioner: None,
            cadence: Arc::new(Cadence::new(CADENCE_MAX_SIZE, Arc::new(WallClock))),
            in_memory_ttl: NO_THROTTLE,
        };
        Self {
            store: Arc::clone(&stores.writer),
            teams,
        }
    }

    // the included budget relation comes back nested, exactly as the row serializer writes it
    async fn read_membership(
        &self,
        user_id: &str,
        team_id: &str,
        with_budget: bool,
    ) -> MemberLookup {
        let filter = MembershipFilter {
            user_id: user_id.to_owned(),
            team_id: team_id.to_owned(),
        };
        let query = listed(Some(&filter), &NO_LIMIT, with_budget);
        let client = self.store.session().await?;
        let row = client.query_opt(query.sql, &query.parameters).await?;
        let Some(found) = row else {
            return Ok(None);
        };
        let text: String = found.try_get(0)?;
        let membership = serde_json::from_str::<LiteLLMTeamMembership>(&text)?;
        Ok(Some(membership))
    }

    async fn execute(&self, sql: &str, params: &[&(dyn ToSql + Sync)]) -> WriteResult {
        let client = self.store.session().await?;
        client.execute(sql, params).await.map(drop)?;
        Ok(())
    }
}

// the permission lookup over the same stores, with the deadline and stall tracker both lookups share
fn permission_store(
    stores: &RoutedStores,
    deadline_seconds: f64,
    tracker: Arc<DbLookupStallTracker>,
    tasks: TaskTracker,
) -> Arc<BoundedPermissionStore<PermissionTable>> {
    Arc::new(BoundedPermissionStore {
        table: Arc::new(PermissionTable {
            reader: stores.reader.as_ref().clone(),
            writer: stores.writer.as_ref().clone(),
            availability: Arc::clone(&stores.availability),
            use_writer: false,
        }),
        context: ReadContext {
            default_deadline_seconds: deadline_seconds,
            tracker,
            tasks,
        },
    })
}

#[async_trait]
impl ResetTeams for PostgresMemberResets {
    async fn team(&self, team_id: &str) -> Result<LiteLLMTeamTableCachedObj, TeamLookupError> {
        get_team_object(
            &self.teams,
            TeamRequest {
                team_id,
                source: TeamSource::Writer,
                team_id_upsert: false,
            },
        )
        .await
    }
}

#[async_trait]
impl ResetMembershipDb for PostgresMemberResets {
    async fn membership(&self, user_id: &str, team_id: &str, with_budget: bool) -> MemberLookup {
        self.read_membership(user_id, team_id, with_budget).await
    }

    async fn set_spend(&self, user_id: &str, team_id: &str, spend: Decimal) -> WriteResult {
        self.execute(SPEND_SQL, &[&user_id, &team_id, &spend]).await
    }

    async fn set_budget_id(
        &self,
        user_id: &str,
        team_id: &str,
        budget_id: Option<&str>,
    ) -> WriteResult {
        self.execute(BUDGET_SQL, &[&user_id, &team_id, &budget_id])
            .await
    }

    async fn budget_exists(&self, budget_id: &str) -> Result<bool, ResetDatabaseError> {
        let client = self.store.session().await?;
        let row = client.query_one(BUDGET_EXISTS_SQL, &[&budget_id]).await?;
        Ok(row.get(0))
    }
}

// auth_checks.py's cache and permission reads never serve these two routes; B737 treats a miss as the DB read.
struct NoTeamCache;

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl TeamCache for NoTeamCache {
    async fn read_team(
        &self,
        _key: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamCacheError> {
        Ok(None)
    }

    async fn write_team(
        &self,
        _key: &str,
        _team: &LiteLLMTeamTableCachedObj,
        _ttl: f64,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }

    async fn cache_team(
        &self,
        _team_id: &str,
        _team: &mut LiteLLMTeamTableCachedObj,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }

    async fn read_access_group(
        &self,
        _key: &str,
    ) -> Result<Option<AccessGroupTable>, TeamCacheError> {
        Ok(None)
    }

    async fn cache_access_group(
        &self,
        _access_group_id: &str,
        _table: &AccessGroupTable,
    ) -> Result<(), TeamCacheError> {
        Ok(())
    }
}

struct NoPermissionCache;

#[async_trait]
#[cfg_attr(test, mutants::skip)]
impl ObjectPermissionCache for NoPermissionCache {
    async fn read(&self, _key: &str) -> PermissionAnswer {
        Ok(None)
    }

    async fn write(
        &self,
        _key: &str,
        _permission: &LiteLLMObjectPermissionTable,
        _ttl: f64,
    ) -> Result<(), PermissionCacheError> {
        Ok(())
    }

    fn management_ttl(&self) -> f64 {
        0.0_f64
    }
}
