use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::registry::MembershipInflight;
use betterlite_auth::auth_prefetch::permission::store::{BoundedPermissionStore, PermissionTable};
use betterlite_auth::auth_read::table::ReadContext;
use betterlite_auth::auth_team_lookup::lookup::{
    TeamDatabase, TeamLookup, TeamRequest, TeamSource,
};
use betterlite_auth::auth_team_lookup::store::DatabaseTeamStore;
use betterlite_auth::auth_team_lookup::team::get_team_object;
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::auth_user_lookup::lookup::UserLookupRequest;
use betterlite_auth::membership_load::MembershipLookup;
use betterlite_auth::membership_load::index::SharedMembershipIndex;
use betterlite_auth::membership_load::load::MembershipLoad;
use betterlite_auth::membership_load::rows::DatabaseTeamMembership;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_failures::gate::{DbLookupStallTracker, SystemClock};
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::LiteLLMTeamMembership;
use betterlite_db::team_rows::team::{LiteLLMTeamTable, TeamBase};
use betterlite_db::user_repository::UserRepository;
use betterlite_server_base::team_access::access::{TEAM_OR_ORG_ADMIN, TeamAccess};
use betterlite_server_base::team_access::caller::TeamCaller;
use tokio_util::task::TaskTracker;

use crate::app::spend::cli_writer_store;
use crate::routes::team_state::caches::Uncached;
use crate::state::ServerState;
use betterlite_server_management::team_state::ports::{
    AvailableReads, BlockStore, MemberMeReads, ReadError,
};

const RECORD_SQL: &str =
    "SELECT row_to_json(team)::TEXT FROM \"LiteLLM_TeamTable\" team WHERE team.team_id = $1";
// Prisma's @updatedAt writes the row's updated_at alongside the changed column
const BLOCK_SQL: &str = "UPDATE \"LiteLLM_TeamTable\" team SET \"blocked\" = $2, \"updated_at\" = (NOW() AT TIME ZONE 'UTC') WHERE team.team_id = $1 RETURNING row_to_json(team)::TEXT";
const TEAMS_SQL: &str = "SELECT row_to_json(team)::TEXT FROM \"LiteLLM_TeamTable\" team WHERE team.team_id = ANY($1::text[])";

// The production collaborators of the five routes, resolved once when the router is built.
pub(crate) struct LiveDeps {
    pub(crate) state: Arc<ServerState>,
    store: Option<Arc<PostgresStore>>,
    teams: Option<Arc<TeamLookup>>,
    memberships: Option<Arc<MembershipLookup>>,
    tasks: TaskTracker,
}

impl LiveDeps {
    pub(crate) fn resolve(state: &Arc<ServerState>) -> Self {
        let deadline = state.config.sections.database_failures.deadline_seconds;
        let tasks = TaskTracker::new();
        let store = cli_writer_store(state);
        let teams = store
            .as_ref()
            .map(|database| Arc::new(team_lookup(database, deadline, tasks.clone())));
        let memberships = store
            .as_ref()
            .map(|database| Arc::new(membership_lookup(database, deadline, tasks.clone())));
        Self {
            state: Arc::clone(state),
            store,
            teams,
            memberships,
            tasks,
        }
    }
}

fn team_lookup(store: &Arc<PostgresStore>, deadline: f64, tasks: TaskTracker) -> TeamLookup {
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
            reader: store.as_ref().clone(),
            writer: store.as_ref().clone(),
            availability: Arc::new(Availability::default()),
            use_writer: false,
        }),
        context,
    });
    TeamLookup {
        cache: Arc::new(Uncached),
        permission_cache: Arc::new(Uncached),
        database: Some(TeamDatabase {
            store: Arc::new(DatabaseTeamStore {
                reader: store.as_ref().clone(),
                writer: store.as_ref().clone(),
                availability: Arc::new(Availability::default()),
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

fn membership_lookup(
    store: &Arc<PostgresStore>,
    deadline: f64,
    tasks: TaskTracker,
) -> MembershipLookup {
    MembershipLookup {
        cache: Arc::new(Uncached),
        rows: Some(Arc::new(DatabaseTeamMembership {
            writer: Arc::clone(store),
            reader: Arc::clone(store),
            availability: Arc::new(Availability::default()),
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

fn decode_team(text: &str) -> Result<LiteLLMTeamTable, ReadError> {
    match serde_json::from_str::<JsonData>(text) {
        Ok(value) => LiteLLMTeamTable::try_from(value).map_err(ReadError::TeamRow),
        Err(error) => Err(ReadError::Decode(error)),
    }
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
impl MemberMeReads for LiveDeps {
    fn connected(&self) -> bool {
        self.store.is_some()
    }

    async fn team(&self, team_id: &str) -> Result<Option<LiteLLMTeamTableCachedObj>, ReadError> {
        let teams = self.teams.as_deref().ok_or(ReadError::Unavailable)?;
        let object = get_team_object(
            teams,
            TeamRequest {
                team_id,
                source: TeamSource::CacheThenDatabase,
                team_id_upsert: false,
            },
        )
        .await
        .map_err(ReadError::TeamLookup)?;
        Ok(Some(object))
    }

    async fn membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, ReadError> {
        let memberships = self.memberships.as_deref().ok_or(ReadError::Unavailable)?;
        memberships
            .get_team_membership(Some(user_id), Some(team_id))
            .await
            .map_err(ReadError::MembershipLookup)
    }

    async fn user(&self, user_id: &str) -> Result<Option<LiteLLMUserTable>, ReadError> {
        let lookup = self
            .state
            .auth_key_validation
            .user_lookup(&self.state, Some(&self.tasks))
            .ok_or(ReadError::Unavailable)?;
        lookup
            .get_user_object(UserLookupRequest {
                user_id: Some(user_id),
                sso_user_id: None,
                user_email: None,
                user_id_upsert: false,
                check_db_only: None,
            })
            .await
            .map_err(ReadError::UserLookup)
    }
}

#[async_trait]
impl BlockStore for LiveDeps {
    fn connected(&self) -> bool {
        self.store.is_some()
    }

    async fn record(&self, team_id: &str) -> Result<Option<LiteLLMTeamTable>, ReadError> {
        let Some(store) = self.store.as_ref() else {
            return Err(ReadError::Unavailable);
        };
        let text = read_team_text(store, RECORD_SQL, team_id).await?;
        text.map(|body| decode_team(&body)).transpose()
    }

    async fn set_blocked(
        &self,
        team_id: &str,
        blocked: bool,
    ) -> Result<Option<LiteLLMTeamTable>, ReadError> {
        let store = self.store.as_ref().ok_or(ReadError::Unavailable)?;
        let client = store.session().await.map_err(ReadError::Session)?;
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
        self.store.is_some()
    }

    async fn user(&self, user_id: Option<&str>) -> Result<Option<LiteLLMUserTable>, ReadError> {
        let Some(caller_id) = user_id else {
            return Ok(None);
        };
        let store = self.store.as_ref().ok_or(ReadError::Unavailable)?;
        let client = store.session().await.map_err(ReadError::Session)?;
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
        let store = self.store.as_ref().ok_or(ReadError::Unavailable)?;
        let client = store.session().await.map_err(ReadError::Session)?;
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
