use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_prefetch::permission::store::{BoundedPermissionStore, PermissionTable};
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::store::DatabaseTeamStore;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_auth::membership_load::index::SharedMembershipIndex;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_auth::membership_load::rows::DatabaseTeamMembership;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::stores::RoutedStores;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase};
use betterlite_db::user_repository::UserRepository;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use tokio_util::task::TaskTracker;

use crate::routes::team_state::caches::Uncached;
use crate::state::ServerState;
use crate::state::shared::routed_stores;
use betterlite_server_management::team_state::ports::{AvailableReads, BlockStore, ReadError};

mod member_me;

const RECORD_SQL: &str =
    "SELECT row_to_json(team)::TEXT FROM \"LiteLLM_TeamTable\" team WHERE team.team_id = $1";
// Prisma's @updatedAt writes the row's updated_at alongside the changed column
const BLOCK_SQL: &str = "UPDATE \"LiteLLM_TeamTable\" team SET \"blocked\" = $2, \"updated_at\" = (NOW() AT TIME ZONE 'UTC') WHERE team.team_id = $1 RETURNING row_to_json(team)::TEXT";
const TEAMS_SQL: &str = "SELECT row_to_json(team)::TEXT FROM \"LiteLLM_TeamTable\" team WHERE team.team_id = ANY($1::text[])";

// The production collaborators of the five routes, resolved once when the router is built.
pub(crate) struct LiveDeps {
    pub(crate) state: Arc<ServerState>,
    stores: Option<RoutedStores>,
    teams: Option<Arc<TeamLookup>>,
    memberships: Option<Arc<MembershipLookup>>,
    tasks: TaskTracker,
}

impl LiveDeps {
    pub(crate) fn resolve(state: &Arc<ServerState>) -> Self {
        let deadline = state.config.sections.database_failures.deadline_seconds;
        let tasks = TaskTracker::new();
        let stores = routed_stores(state);
        let teams = stores
            .as_ref()
            .map(|database| Arc::new(team_lookup(database, deadline, tasks.clone())));
        let memberships = stores
            .as_ref()
            .map(|database| Arc::new(membership_lookup(database, deadline, tasks.clone())));
        Self {
            state: Arc::clone(state),
            stores,
            teams,
            memberships,
            tasks,
        }
    }
}

fn team_lookup(stores: &RoutedStores, deadline: f64, tasks: TaskTracker) -> TeamLookup {
    let tracker = Arc::new(DbLookupStallTracker {
        clock: SystemClock,
        last_hit: Mutex::new(None),
    });
    let context = ReadContext {
        default_deadline_seconds: deadline,
        tracker: Arc::clone(&tracker),
        tasks: tasks.clone(),
    };
    let permission = Arc::new(BoundedPermissionStore {
        table: Arc::new(PermissionTable {
            reader: stores.reader.as_ref().clone(),
            writer: stores.writer.as_ref().clone(),
            availability: Arc::clone(&stores.availability),
            use_writer: false,
        }),
        context,
    });
    TeamLookup {
        cache: Arc::new(Uncached),
        permission_cache: Arc::new(Uncached),
        database: Some(TeamDatabase {
            store: Arc::new(DatabaseTeamStore {
                reader: stores.reader.as_ref().clone(),
                writer: stores.writer.as_ref().clone(),
                availability: Arc::clone(&stores.availability),
                default_deadline_seconds: deadline,
                tracker,
                tasks,
            }),
            permission_reader: Arc::<BoundedPermissionStore<PermissionTable>>::clone(&permission),
            permission_writer: permission,
        }),
        provisioner: None,
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        in_memory_ttl: 0,
    }
}

fn membership_lookup(stores: &RoutedStores, deadline: f64, tasks: TaskTracker) -> MembershipLookup {
    MembershipLookup {
        cache: Arc::new(Uncached),
        rows: Some(Arc::new(DatabaseTeamMembership {
            writer: Arc::clone(&stores.writer),
            reader: Arc::clone(&stores.reader),
            availability: Arc::clone(&stores.availability),
            default_deadline_seconds: deadline,
            tracker: Arc::new(DbLookupStallTracker {
                clock: SystemClock,
                last_hit: Mutex::new(None),
            }),
            tasks: tasks.clone(),
        })),
        index: Arc::new(SharedMembershipIndex::new(Arc::new(MembershipInflight::<
            MembershipLoad,
        >::default()))),
        tasks,
    }
}

// The prisma model reads a NULL array column as [], so a raw row without those columns still validates
fn decode_team(text: &str) -> Result<LiteLLMTeamTable, ReadError> {
    let mut value = serde_json::from_str::<JsonData>(text).map_err(ReadError::Decode)?;
    if let JsonData::Object(fields) = &mut value {
        for field in [
            "admins",
            "members",
            "models",
            "team_member_permissions",
            "access_group_ids",
            "policies",
            "default_team_member_models",
        ] {
            if matches!(fields.get(field), Some(JsonData::Null)) {
                fields.insert(field.to_owned(), JsonData::Array(Vec::new()));
            }
        }
    }
    LiteLLMTeamTable::try_from(value).map_err(ReadError::TeamRow)
}

async fn read_team_text(
    store: &PostgresStore,
    sql: &str,
    team_id: &str,
) -> Result<Option<String>, ReadError> {
    let client = store.session().await.map_err(ReadError::Session)?;
    let found = client
        .query_opt(sql, &[&team_id])
        .await
        .map_err(ReadError::Query)?;
    let Some(row) = found else {
        return Ok(None);
    };
    row.try_get(0).map_err(ReadError::Query)
}

#[async_trait]
impl BlockStore for LiveDeps {
    fn connected(&self) -> bool {
        self.stores.is_some()
    }

    async fn record(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, ReadError> {
        let Some(stores) = self.stores.as_ref() else {
            return Err(ReadError::Unavailable);
        };
        let text = read_team_text(stores.read_target(), RECORD_SQL, team_id).await?;
        text.map(|body| decode_team(&body)).transpose()
    }

    async fn set_blocked(
        &self,
        team_id: &str,
        blocked: bool,
    ) -> Result<Option<LiteLLMTeamTable>, ReadError> {
        let stores = self.stores.as_ref().ok_or(ReadError::Unavailable)?;
        let client = stores.writer.session().await.map_err(ReadError::Session)?;
        let found = client
            .query_opt(BLOCK_SQL, &[&team_id, &blocked])
            .await
            .map_err(ReadError::Query)?;
        let Some(row) = found else {
            return Ok(None);
        };
        let text: String = row.try_get(0).map_err(ReadError::Query)?;
        Ok(Some(decode_team(&text)?))
    }

    async fn allowed(
        &self,
        caller: &UserAPIKeyAuth,
        team: &TeamBase<String>,
    ) -> Result<bool, ReadError> {
        let lookup = self
            .state
            .auth_key_validation
            .user_lookup(&self.state, Some(&self.tasks))
            .ok_or(ReadError::Unavailable)?;
        let access = TeamAccess::from(lookup);
        let team_caller = TeamCaller::try_from(caller).map_err(ReadError::Access)?;
        access
            .allows(&team_caller, team, &TEAM_OR_ORG_ADMIN)
            .await
            .map_err(ReadError::Access)
    }
}

#[async_trait]
impl AvailableReads for LiveDeps {
    fn connected(&self) -> bool {
        self.stores.is_some()
    }

    async fn user(&self, user_id: Option<&str>) -> Result<Option<LiteLLMUserTable>, ReadError> {
        let Some(caller_id) = user_id else {
            return Ok(None);
        };
        let stores = self.stores.as_ref().ok_or(ReadError::Unavailable)?;
        let client = stores
            .read_target()
            .session()
            .await
            .map_err(ReadError::Session)?;
        let repository = UserRepository {
            db: Some(&client),
            writer_db: None,
            use_writer: false,
        };
        repository
            .find_by_id(caller_id)
            .await
            .map_err(ReadError::UserRow)
    }

    async fn teams_by_ids(&self, team_ids: &[String]) -> Result<Vec<LiteLLMTeamTable>, ReadError> {
        let stores = self.stores.as_ref().ok_or(ReadError::Unavailable)?;
        let client = stores
            .read_target()
            .session()
            .await
            .map_err(ReadError::Session)?;
        let ids: Vec<String> = team_ids.to_vec();
        let rows = client
            .query(TEAMS_SQL, &[&ids])
            .await
            .map_err(ReadError::Query)?;
        let mut teams = Vec::with_capacity(rows.len());
        for row in &rows {
            let text: String = row.try_get(0).map_err(ReadError::Query)?;
            teams.push(decode_team(&text)?);
        }
        Ok(teams)
    }
}
