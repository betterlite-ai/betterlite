use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::jwt_settings::groups::{RouteFields, TeamFields};
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::database_failures::deadline::DbLookupError;
use betterlite_db::database_faults::ErrorType;
use betterlite_db::postgres_store::errors::DbError;
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use betterlite_db::team_rows::membership::{Counter, LiteLLMTeamMembership};
use betterlite_db::team_rows::team::LiteLLMTeamTable;
use betterlite_models::decisions::Json;
use tokio_util::task::TaskTracker;

use crate::auth_cache::AuthCacheError;
use crate::auth_invalidation::registry::MembershipInflight;
use crate::auth_model_patterns::decision::ModelAccessContext;
use crate::auth_model_patterns::pattern::UnresolvedProviderInference;
use crate::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError, PermissionError,
};
use crate::auth_prefetch::permission::store::ObjectPermissionStore;
use crate::auth_read::table::AuthReadError;
use crate::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use crate::auth_team_lookup::ports::{
    StoreAnswer, TeamCache, TeamCacheError, TeamProvisioner, TeamSeed, TeamStore,
};
use crate::auth_user_lookup::cadence::{Cadence, WallClock};
use crate::auth_user_lookup::ports::PortError;
use crate::jwt_db_teams::error::DbTeamsError;
use crate::jwt_db_teams::settings::DbTeamSettings;
use crate::membership_load::MembershipLookup;
use crate::membership_load::cache::MembershipCache;
use crate::membership_load::error::{MembershipLoadError, MembershipReadFailure};
use crate::membership_load::index::SharedMembershipIndex;
use crate::membership_load::load::MembershipLoad;
use crate::membership_load::rows::TeamMembershipRows;
use crate::pass_through_registry::{
    PassThroughMetadata, PassThroughRegistry, PassThroughRouteType,
};

static UNRESOLVED_PROVIDER: UnresolvedProviderInference = UnresolvedProviderInference;

// every team read a test makes, served from the rows it seeds
#[derive(Default)]
pub(crate) struct Script {
    pub(crate) teams: BTreeMap<String, JsonData>,
    pub(crate) provisioned: BTreeMap<String, JsonData>,
    pub(crate) events: Mutex<Vec<String>>,
}

impl Script {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub(crate) fn with_team(mut self, text: &str) -> Self {
        let row = json(text);
        let id = team_from(&row).fields.base.team_id;
        self.teams.insert(id, row);
        self
    }

    // a row that does not validate, stored under the id the lookup asks for
    #[must_use]
    pub(crate) fn with_raw(mut self, team_id: &str, text: &str) -> Self {
        self.teams.insert(team_id.to_owned(), json(text));
        self
    }

    #[must_use]
    pub(crate) fn with_provisioned(mut self, text: &str) -> Self {
        let row = json(text);
        let id = team_from(&row).fields.base.team_id;
        self.provisioned.insert(id, row);
        self
    }

    pub(crate) fn events(&self) -> Vec<String> {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn record(&self, event: String) {
        self.events
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(event);
    }
}

#[async_trait]
impl TeamCache for Script {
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

#[async_trait]
impl TeamStore for Script {
    async fn find_team(&self, team_id: &str, _use_writer: bool) -> StoreAnswer<Option<JsonData>> {
        self.record(format!("team {team_id}"));
        Ok(self.teams.get(team_id).cloned())
    }

    async fn find_by_alias(&self, _team_alias: &str) -> StoreAnswer<Vec<JsonData>> {
        Ok(Vec::new())
    }

    async fn find_access_group(
        &self,
        _access_group_id: &str,
        _use_writer: bool,
    ) -> StoreAnswer<Option<JsonData>> {
        Ok(None)
    }
}

#[async_trait]
impl ObjectPermissionStore for Script {
    async fn find_permission(&self, _id: &str) -> Result<Option<JsonData>, PermissionError> {
        Ok(None)
    }
}

#[async_trait]
impl ObjectPermissionCache for Script {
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
        0.0
    }
}

#[async_trait]
impl TeamProvisioner for Script {
    async fn create(&self, seed: TeamSeed) -> Result<LiteLLMTeamTable, PortError> {
        self.record(format!("provision {}", seed.team_id));
        self.provisioned
            .get(&seed.team_id)
            .map(team_from)
            .ok_or_else(|| PortError::new("no provisioned row"))
    }
}

#[must_use]
pub(crate) fn lookup(script: &Arc<Script>, database: bool) -> TeamLookup {
    let cache: Arc<dyn TeamCache> = Arc::<Script>::clone(script);
    let permission_cache: Arc<dyn ObjectPermissionCache> = Arc::<Script>::clone(script);
    let store: Arc<dyn TeamStore> = Arc::<Script>::clone(script);
    let reader: Arc<dyn ObjectPermissionStore> = Arc::<Script>::clone(script);
    let writer: Arc<dyn ObjectPermissionStore> = Arc::<Script>::clone(script);
    let provisioner: Arc<dyn TeamProvisioner> = Arc::<Script>::clone(script);
    TeamLookup {
        cache,
        permission_cache,
        database: database.then(|| TeamDatabase {
            store,
            permission_reader: Arc::clone(&reader),
            permission_writer: writer,
        }),
        provisioner: Some(provisioner),
        cadence: Arc::new(Cadence::new(1024, Arc::new(WallClock))),
        in_memory_ttl: 0,
    }
}

// the membership rows a test seeds, with a switch that makes every read fail as an outage
#[derive(Default)]
pub(crate) struct Memberships {
    rows: Mutex<BTreeMap<(String, String), LiteLLMTeamMembership>>,
    outage: AtomicBool,
    calls: Mutex<Vec<(String, String)>>,
}

impl Memberships {
    #[must_use]
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub(crate) fn member(&self, user_id: &str, team_id: &str) {
        self.rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                (user_id.to_owned(), team_id.to_owned()),
                LiteLLMTeamMembership {
                    user_id: user_id.to_owned(),
                    team_id: team_id.to_owned(),
                    budget_id: None,
                    spend: Counter(None),
                    total_spend: Counter(None),
                    litellm_budget_table: None,
                },
            );
    }

    pub(crate) fn fail_as_outage(&self) {
        self.outage.store(true, Ordering::SeqCst);
    }

    pub(crate) fn calls(&self) -> Vec<(String, String)> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait]
impl MembershipCache for Memberships {
    fn management_ttl(&self) -> f64 {
        0.0
    }

    async fn read(&self, _key: &str, _local_only: bool) -> Result<Option<Json>, AuthCacheError> {
        Ok(None)
    }

    async fn write_membership(
        &self,
        _key: &str,
        _membership: &LiteLLMTeamMembership,
        _ttl: Option<f64>,
    ) -> Result<(), AuthCacheError> {
        Ok(())
    }

    async fn write_absent(&self, _key: &str, _ttl: Option<f64>) -> Result<(), AuthCacheError> {
        Ok(())
    }
}

#[async_trait]
impl TeamMembershipRows for Memberships {
    async fn find_membership(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<Option<LiteLLMTeamMembership>, MembershipReadFailure> {
        self.calls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push((user_id.to_owned(), team_id.to_owned()));
        if self.outage.load(Ordering::SeqCst) {
            return Err(MembershipReadFailure::Table {
                source: Box::new(AuthReadError::Lookup(DbLookupError::Database(DbError {
                    error_type: ErrorType::Connect,
                    message: "the membership read failed".to_owned(),
                    code: None,
                    meta_code: None,
                    traceback_modules: Vec::new(),
                    cause: None,
                }))),
            });
        }
        Ok(self
            .rows
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&(user_id.to_owned(), team_id.to_owned()))
            .cloned())
    }
}

#[must_use]
pub(crate) fn membership_lookup(fake: &Arc<Memberships>, database: bool) -> MembershipLookup {
    let cache: Arc<dyn MembershipCache> = Arc::<Memberships>::clone(fake);
    let rows: Option<Arc<dyn TeamMembershipRows>> =
        database.then(|| Arc::<Memberships>::clone(fake) as Arc<dyn TeamMembershipRows>);
    MembershipLookup {
        cache,
        rows,
        index: Arc::new(SharedMembershipIndex::new(Arc::new(MembershipInflight::<
            MembershipLoad,
        >::default()))),
        tasks: TaskTracker::new(),
    }
}

// B869's own defaults: the upsert switch off and the five default team route groups
#[must_use]
pub(crate) fn settings() -> DbTeamSettings {
    DbTeamSettings::from_fields(&TeamFields::default(), &RouteFields::default())
}

#[must_use]
pub(crate) fn settings_with(team_id_upsert: bool, team_allowed_routes: &[&str]) -> DbTeamSettings {
    let routes = RouteFields {
        admin_jwt_scope: String::new(),
        admin_allowed_routes: Vec::new(),
        team_allowed_routes: team_allowed_routes
            .iter()
            .map(|route| (*route).to_owned())
            .collect(),
        public_allowed_routes: Vec::new(),
    };
    let teams = TeamFields {
        team_id_jwt_field: None,
        team_id_upsert,
        team_ids_jwt_field: None,
        upsert_sso_user_to_team: false,
        team_id_default: None,
        team_alias_jwt_field: None,
    };
    DbTeamSettings::from_fields(&teams, &routes)
}

#[must_use]
pub(crate) fn context(global_model_aliases: &BTreeMap<String, String>) -> ModelAccessContext<'_> {
    ModelAccessContext {
        view: None,
        global_model_aliases,
        compaction: None,
        provider: &UNRESOLVED_PROVIDER,
        max_recurse_depth: 100,
    }
}

#[must_use]
pub(crate) fn protected_registry(route: &str, method: &str) -> PassThroughRegistry {
    PassThroughRegistry {
        root_path: String::new(),
        registrations: vec![(
            format!("p1:exact:{route}:{method}"),
            PassThroughMetadata {
                endpoint_id: "p1".to_owned(),
                route_type: PassThroughRouteType::Exact,
                path: route.to_owned(),
                methods: vec![method.to_owned()],
                auth: Some(true),
            },
        )],
    }
}

#[must_use]
pub(crate) fn open_registry() -> PassThroughRegistry {
    PassThroughRegistry {
        root_path: String::new(),
        registrations: Vec::new(),
    }
}

#[must_use]
pub(crate) fn headers(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[must_use]
pub(crate) fn json(text: &str) -> JsonData {
    serde_json::from_str(text).expect("the fixture is valid JSON")
}

#[must_use]
pub(crate) fn team(text: &str) -> LiteLLMTeamTable {
    team_from(&json(text))
}

fn team_from(row: &JsonData) -> LiteLLMTeamTable {
    LiteLLMTeamTable::try_from(row.clone()).expect("the team row validates")
}

// the status, type and message B757 puts on the wire for a fallback failure
#[must_use]
pub(crate) fn rendered(error: DbTeamsError) -> (u16, String, String) {
    let exception = error.into_proxy_exception();
    let status = exception.code.parse().expect("the status is numeric");
    (status, exception.error_type, exception.message)
}
