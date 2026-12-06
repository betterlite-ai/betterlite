#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, ready};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::{Body, to_bytes};
use axum::http::Request;
use betterlite_auth::agent_registry::AgentRegistry;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_models::decisions::Json;
use betterlite_server_base::auth_context::AuthContext;
use chrono::NaiveDateTime;
use rust_decimal::Decimal;
use tower::ServiceExt as _;

use crate::access_group_read::cache::AccessGroupRecordCache;
use crate::access_group_read::database::AccessGroupReadDatabase;
use crate::access_group_read::http::{AccessGroupReadState, routes};
use crate::access_group_read::names::DisplayNames;
use crate::access_group_read::protocols::error::AccessGroupStoreError;
use crate::access_group_read::protocols::records::{AccessGroupRecord, TeamRecord};
use crate::access_group_read::protocols::tables::{TeamTable, TeamWhere};
use crate::management_display_names::{DisplayNameError, DisplayNameStore};

// Both fake readers answer rows or the store error B10056 defines
type TeamRows = Result<Vec<TeamRecord>, AccessGroupStoreError>;

// The one stored lookup a fake is told to fail; a single field keeps clippy's bool limit off the fakes
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Failure {
    #[default]
    None,
    List,
    Find,
    Teams,
    Mcp,
    Agents,
    Keys,
}

#[derive(Default)]
pub(crate) struct Counters {
    pub(crate) list: AtomicUsize,
    pub(crate) find: AtomicUsize,
    pub(crate) teams: AtomicUsize,
    pub(crate) mcp: AtomicUsize,
    pub(crate) agents: AtomicUsize,
    pub(crate) keys: AtomicUsize,
    pub(crate) mcp_ids: Mutex<Vec<String>>,
    pub(crate) agent_ids: Mutex<Vec<String>>,
    pub(crate) key_ids: Mutex<Vec<String>>,
    pub(crate) team_filter: Mutex<Option<TeamWhere>>,
}

#[derive(Clone, Default)]
pub(crate) struct FakeDatabase {
    pub(crate) groups: Vec<AccessGroupRecord>,
    pub(crate) teams: Vec<TeamRecord>,
    pub(crate) failure: Failure,
    pub(crate) counters: Arc<Counters>,
}

// The same filter semantics both fake tables answer with; each one records or fails its own way
fn teams_matching(teams: &[TeamRecord], filter: &TeamWhere) -> Vec<TeamRecord> {
    teams
        .iter()
        .filter(|team| match filter {
            TeamWhere::IdIn(ids) => ids.contains(&team.team_id),
            TeamWhere::CarryingAny(groups) => team
                .access_group_ids
                .as_deref()
                .unwrap_or_default()
                .iter()
                .any(|group_id| groups.contains(group_id)),
            TeamWhere::CarryingAnyOrIdIn { groups, ids } => {
                team.access_group_ids
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .any(|group_id| groups.contains(group_id))
                    || ids.contains(&team.team_id)
            }
        })
        .cloned()
        .collect()
}

impl AccessGroupReadDatabase for FakeDatabase {
    fn list_newest_first(
        &self,
    ) -> impl Future<Output = Result<Vec<AccessGroupRecord>, AccessGroupStoreError>> + Send {
        self.counters.list.fetch_add(1, Ordering::SeqCst);
        if self.failure == Failure::List {
            return ready(Err(AccessGroupStoreError::Database(DbError::NoDbConnected)));
        }
        ready(Ok(self.groups.clone()))
    }

    fn find_by_id(
        &self,
        access_group_id: &str,
    ) -> impl Future<Output = Result<Option<AccessGroupRecord>, AccessGroupStoreError>> + Send {
        self.counters.find.fetch_add(1, Ordering::SeqCst);
        if self.failure == Failure::Find {
            return ready(Err(AccessGroupStoreError::Database(DbError::NoDbConnected)));
        }
        ready(Ok(self
            .groups
            .iter()
            .find(|group| group.access_group_id == access_group_id)
            .cloned()))
    }

    fn find_teams(&self, filter: &TeamWhere) -> impl Future<Output = TeamRows> + Send {
        self.counters.teams.fetch_add(1, Ordering::SeqCst);
        *self.counters.team_filter.lock().expect("team filter") = Some(filter.clone());
        if self.failure == Failure::Teams {
            return ready(Err(AccessGroupStoreError::Database(DbError::NoDbConnected)));
        }
        ready(Ok(teams_matching(&self.teams, filter)))
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeNameStore {
    pub(crate) mcp: BTreeMap<String, String>,
    pub(crate) agents: BTreeMap<String, String>,
    pub(crate) keys: BTreeMap<String, String>,
    pub(crate) failure: Failure,
    pub(crate) counters: Arc<Counters>,
}

// Every batch counts its call and answers from its own map; only the category differs
macro_rules! name_batch {
    ($method:ident, $field:ident, $counter:ident, $ids:ident, $fail:ident, $message:literal) => {
        fn $method(
            &self,
            ids: BTreeSet<String>,
        ) -> impl Future<Output = Result<BTreeMap<String, String>, DisplayNameError>> + Send {
            self.counters.$counter.fetch_add(1, Ordering::SeqCst);
            *self.counters.$ids.lock().expect($message) = ids.iter().cloned().collect();
            if self.failure == Failure::$fail {
                return ready(Err(DisplayNameError::Database(DbError::NoDbConnected)));
            }
            ready(Ok(ids
                .iter()
                .filter_map(|id| self.$field.get(id).map(|name| (id.clone(), name.clone())))
                .collect()))
        }
    };
}

impl DisplayNameStore for FakeNameStore {
    name_batch!(mcp_server_names, mcp, mcp, mcp_ids, Mcp, "mcp ids");
    name_batch!(agent_names, agents, agents, agent_ids, Agents, "agent ids");
    name_batch!(key_names, keys, keys, key_ids, Keys, "key ids");
}

pub(crate) fn display_names(store: FakeNameStore) -> DisplayNames<FakeNameStore> {
    DisplayNames {
        store,
        registry: Arc::new(AgentRegistry::default()),
        config_servers: BTreeMap::new(),
    }
}

pub(crate) fn caller(user_role: &str) -> AuthContext {
    let mut fields = BTreeMap::new();
    fields.insert("user_id".to_owned(), JsonData::String("caller".to_owned()));
    fields.insert(
        "user_role".to_owned(),
        JsonData::String(user_role.to_owned()),
    );
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(fields)).expect("the caller key builds");
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: "caller".to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: None,
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey(Some(key)),
        },
    }
}

pub(crate) fn group(access_group_id: &str) -> AccessGroupRecord {
    let created_at = NaiveDateTime::parse_from_str("2020-01-01T00:00:00", "%Y-%m-%dT%H:%M:%S")
        .expect("the timestamp parses");
    AccessGroupRecord {
        access_group_id: access_group_id.to_owned(),
        access_group_name: format!("name-{access_group_id}"),
        description: None,
        access_model_names: Some(Vec::new()),
        access_mcp_server_ids: Some(Vec::new()),
        access_agent_ids: Some(Vec::new()),
        assigned_team_ids: Some(Vec::new()),
        assigned_key_ids: Some(Vec::new()),
        created_at,
        created_by: None,
        updated_at: created_at,
        updated_by: None,
    }
}

pub(crate) fn team(
    team_id: &str,
    team_alias: Option<&str>,
    carried: Option<&[String]>,
) -> TeamRecord {
    TeamRecord {
        team_id: team_id.to_owned(),
        team_alias: team_alias.map(str::to_owned),
        access_group_ids: carried.map(<[String]>::to_vec),
    }
}

#[derive(Clone, Default)]
pub(crate) struct FakeTeamTable {
    pub(crate) teams: Vec<TeamRecord>,
    pub(crate) filters: Arc<Mutex<Vec<TeamWhere>>>,
}

impl TeamTable for FakeTeamTable {
    fn find(
        &self,
        _team_id: &str,
    ) -> impl Future<Output = Result<Option<TeamRecord>, AccessGroupStoreError>> + Send {
        ready(Err(AccessGroupStoreError::RecordNotFound))
    }

    fn find_many(&self, filter: &TeamWhere) -> impl Future<Output = TeamRows> + Send {
        self.filters
            .lock()
            .expect("team filters")
            .push(filter.clone());
        ready(Ok(teams_matching(&self.teams, filter)))
    }

    fn set_access_group_ids(
        &self,
        _team_id: &str,
        _ids: &[String],
    ) -> impl Future<Output = Result<(), AccessGroupStoreError>> + Send {
        ready(Err(AccessGroupStoreError::RecordNotFound))
    }
}

#[derive(Default)]
pub(crate) struct RecordingCache {
    pub(crate) calls: Mutex<Vec<(String, AccessGroupTable)>>,
    pub(crate) fail: bool,
}

impl AccessGroupRecordCache for RecordingCache {
    fn cache_access_group(
        &self,
        access_group_id: &str,
        table: &AccessGroupTable,
    ) -> impl Future<Output = Result<(), InvalidationError>> + Send {
        if self.fail {
            return ready(Err(InvalidationError::Timestamp(Decimal::from(1))));
        }
        self.calls
            .lock()
            .expect("cache calls")
            .push((access_group_id.to_owned(), table.clone()));
        ready(Ok(()))
    }
}

pub(crate) fn database(groups: Vec<AccessGroupRecord>, teams: Vec<TeamRecord>) -> FakeDatabase {
    FakeDatabase {
        groups,
        teams,
        failure: Failure::None,
        counters: Arc::new(Counters::default()),
    }
}

pub(crate) type ReadState = Arc<AccessGroupReadState<FakeDatabase, DisplayNames<FakeNameStore>>>;

pub(crate) fn read_state(database: Option<FakeDatabase>, names: FakeNameStore) -> ReadState {
    Arc::new(AccessGroupReadState {
        database,
        names: display_names(names),
    })
}

pub(crate) async fn call(state: ReadState, uri: &str, context: &AuthContext) -> (u16, Json) {
    let request = Request::builder()
        .method("GET")
        .uri(uri)
        .extension(context.clone())
        .body(Body::empty())
        .expect("the request builds");
    let response = routes(state)
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the body reads");
    let body = serde_json::from_slice(&bytes).expect("the body is JSON");
    (status, body)
}

pub(crate) fn fixture(text: &str) -> Json {
    serde_json::from_str(text).expect("the expected body parses")
}

pub(crate) fn field<'value>(value: &'value Json, name: &str) -> &'value Json {
    match value {
        Json::Object(fields) => fields
            .get(name)
            .unwrap_or_else(|| panic!("the body has no {name} field")),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
            panic!("the body is not an object")
        }
    }
}

pub(crate) fn items(value: &Json) -> &[Json] {
    match value {
        Json::List(rows) => rows,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_) => {
            panic!("the body is not a list")
        }
    }
}

pub(crate) fn text_of(value: &Json) -> &str {
    match value {
        Json::Text(text) => text,
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => {
            panic!("the value is not text")
        }
    }
}
