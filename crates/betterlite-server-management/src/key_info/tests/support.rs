use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::future::ready;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_prefetch::permission::lookup::{
    ObjectPermissionCache, PermissionAnswer, PermissionCacheError, PermissionError,
};
use betterlite_auth::auth_prefetch::permission::store::ObjectPermissionStore;
use betterlite_auth::auth_team_lookup::lookup::{TeamDatabase, TeamLookup};
use betterlite_auth::auth_team_lookup::ports::{StoreAnswer, TeamCache, TeamCacheError, TeamStore};
use betterlite_auth::auth_user_lookup::cadence::{Cadence, WallClock};
use betterlite_auth::budget_primitives::window_start::DurationParser;
use betterlite_auth::model_budget_values::usage_report::ModelBudgetUsage;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_db::budget_permission_rows::{JsonData, LiteLLMObjectPermissionTable};
use betterlite_db::resource_rows::access_group::AccessGroupTable;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use chrono::{DateTime, TimeZone as _, Utc};
use rust_decimal::Decimal;
use sha2::{Digest as _, Sha256};

use super::super::info::{KeyInfoContext, KeyInfoResponse};
use super::super::source::{KeyInfoRow, KeyInfoSource, KeyInfoSourceError};
use super::super::spend::{KeySpend, KeySpendError, WindowSpendRequest};

pub(super) const KEY_TEAM: &str =
    r#"{"team_id":"team-1","members_with_roles":[{"user_id":"member-1","role":"user"}]}"#;

pub(super) const PERMISSION_DUMP: &str = r#"{
    "id":"perm-1","agents_table":null,"end_users":null,"organizations":null,
    "projects":null,"teams":null,"users":null,"verification_tokens":null
}"#;

pub(super) fn json(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

pub(super) fn row(text: &str) -> KeyInfoRow {
    let JsonData::Object(fields) = json(text) else {
        panic!("a fake key row must be an object");
    };
    fields
}

pub(super) fn window(text: &str) -> BTreeMap<String, JsonData> {
    row(text)
}

pub(super) fn text(value: &str) -> JsonData {
    JsonData::String(value.to_owned())
}

pub(super) fn sha256(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

pub(super) fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap()
}

pub(super) fn context<'lookup>(
    teams: &'lookup TeamLookup,
    now: DateTime<Utc>,
    durations: &'lookup (dyn DurationParser + Sync),
) -> KeyInfoContext<'lookup> {
    KeyInfoContext {
        teams,
        now,
        durations,
    }
}

pub(super) fn caller(
    role: Option<UserRole>,
    api_key: Option<&str>,
    user_id: Option<&str>,
) -> UserAPIKeyAuth {
    let mut fields: BTreeMap<String, JsonData> = BTreeMap::new();
    if let Some(granted) = role {
        fields.insert("user_role".to_owned(), text(&granted.to_string()));
    }
    if let Some(given) = api_key {
        fields.insert("api_key".to_owned(), text(given));
    }
    if let Some(given) = user_id {
        fields.insert("user_id".to_owned(), text(given));
    }
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

// B2325's parser for the tests: 1h is the only duration the clock knows
pub(super) struct Hours;

impl DurationParser for Hours {
    fn seconds(&self, spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        (spec == "1h").then_some(3_600)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct RecordedWindow {
    pub(super) counter_key: String,
    pub(super) fallback_spend: Decimal,
    pub(super) max_budget: Option<Decimal>,
    pub(super) entity_id: String,
    pub(super) duration: String,
    pub(super) started: bool,
}

#[derive(Default)]
pub(super) struct FakeSpend {
    pub(super) windows: Mutex<BTreeMap<String, Decimal>>,
    pub(super) sequence: Mutex<VecDeque<Decimal>>,
    pub(super) requests: Mutex<Vec<RecordedWindow>>,
    pub(super) model: Mutex<BTreeMap<String, ModelBudgetUsage>>,
    pub(super) model_budgets: Mutex<Vec<BTreeMap<String, JsonData>>>,
    pub(super) model_hashes: Mutex<Vec<String>>,
}

impl FakeSpend {
    pub(super) fn model_usage(spend: Decimal) -> ModelBudgetUsage {
        ModelBudgetUsage {
            current_spend: spend,
            budget_limit: Some(Decimal::from(10_u32)),
            time_period: String::from("1h"),
        }
    }
}

impl KeySpend for FakeSpend {
    fn window_spend(
        &self,
        request: WindowSpendRequest<'_>,
    ) -> impl Future<Output = Result<Decimal, KeySpendError>> + Send {
        let recorded = RecordedWindow {
            counter_key: request.counter_key.clone(),
            fallback_spend: request.fallback_spend,
            max_budget: request.max_budget,
            entity_id: request.entity_id.to_owned(),
            duration: request.duration.to_owned(),
            started: request.start.is_some(),
        };
        self.requests.lock().unwrap().push(recorded);
        let pending = self.sequence.lock().unwrap().pop_front();
        if let Some(next) = pending {
            return ready(Ok(next));
        }
        let windows = self.windows.lock().unwrap();
        ready(Ok(windows
            .get(request.counter_key.as_str())
            .copied()
            .unwrap_or(request.fallback_spend)))
    }

    fn model_spend(
        &self,
        api_key_hash: &str,
        model_max_budget: &BTreeMap<String, JsonData>,
    ) -> impl Future<Output = Result<BTreeMap<String, ModelBudgetUsage>, KeySpendError>> + Send
    {
        self.model_hashes
            .lock()
            .unwrap()
            .push(api_key_hash.to_owned());
        self.model_budgets
            .lock()
            .unwrap()
            .push(model_max_budget.clone());
        ready(Ok(self.model.lock().unwrap().clone()))
    }
}

#[derive(Default)]
pub(super) struct FakeSource {
    pub(super) live: Mutex<Option<KeyInfoRow>>,
    pub(super) deleted: Mutex<Option<KeyInfoRow>>,
    pub(super) aliases: Mutex<Vec<KeyInfoRow>>,
    pub(super) tokens: Mutex<Vec<KeyInfoRow>>,
    pub(super) live_reads: Mutex<Vec<String>>,
    pub(super) deleted_reads: Mutex<Vec<Option<String>>>,
    pub(super) token_reads: Mutex<Vec<Vec<String>>>,
    pub(super) alias_reads: Mutex<Vec<Vec<String>>>,
    pub(super) permission: Mutex<Option<JsonData>>,
    pub(super) attach_count: AtomicUsize,
    pub(super) fail: AtomicBool,
}

fn record_read<R>(
    cell: &Mutex<Option<KeyInfoRow>>,
    log: &Mutex<Vec<R>>,
    entry: R,
) -> Option<KeyInfoRow> {
    let row = cell.lock().unwrap().clone();
    log.lock().unwrap().push(entry);
    row
}

impl KeyInfoSource for FakeSource {
    fn find_live(
        &self,
        hashed_key: &str,
    ) -> impl Future<Output = Result<Option<KeyInfoRow>, KeyInfoSourceError>> + Send {
        if self.fail.load(Ordering::SeqCst) {
            let error = serde_json::from_str::<JsonData>("{").unwrap_err();
            return ready(Err(KeyInfoSourceError::Row(error)));
        }
        self.live_reads.lock().unwrap().push(hashed_key.to_owned());
        ready(Ok(self.live.lock().unwrap().clone()))
    }

    fn find_deleted(
        &self,
        hashed_key: Option<&str>,
    ) -> impl Future<Output = Result<Option<KeyInfoRow>, KeyInfoSourceError>> + Send {
        let logged = hashed_key.map(str::to_owned);
        ready(Ok(record_read(&self.deleted, &self.deleted_reads, logged)))
    }

    fn find_by_aliases(
        &self,
        aliases: &[String],
    ) -> impl Future<Output = Result<Vec<KeyInfoRow>, KeyInfoSourceError>> + Send {
        self.alias_reads.lock().unwrap().push(aliases.to_vec());
        ready(Ok(self.aliases.lock().unwrap().clone()))
    }

    fn find_by_tokens(
        &self,
        tokens: &[String],
    ) -> impl Future<Output = Result<Vec<KeyInfoRow>, KeyInfoSourceError>> + Send {
        self.token_reads.lock().unwrap().push(tokens.to_vec());
        ready(Ok(self.tokens.lock().unwrap().clone()))
    }

    fn attach_object_permission(
        &self,
        row: &mut KeyInfoRow,
    ) -> impl Future<Output = Result<(), KeyInfoSourceError>> + Send {
        self.attach_count.fetch_add(1, Ordering::SeqCst);
        let permission = self.permission.lock().unwrap().clone();
        if let Some(value) = permission {
            row.insert(String::from("object_permission"), value);
        }
        ready(Ok(()))
    }
}

// the team table behind get_team_object, read through the store on every lookup
pub(super) struct World {
    cached: Mutex<Option<LiteLLMTeamTableCachedObj>>,
    row: Mutex<Option<JsonData>>,
}

fn world(team_row: Option<&str>) -> Arc<World> {
    Arc::new(World {
        cached: Mutex::new(None),
        row: Mutex::new(team_row.map(json)),
    })
}

pub(super) fn team_lookup(world: &Arc<World>) -> TeamLookup {
    TeamLookup {
        cache: Arc::<World>::clone(world),
        permission_cache: Arc::<World>::clone(world),
        database: Some(TeamDatabase {
            store: Arc::<World>::clone(world),
            permission_reader: Arc::<World>::clone(world),
            permission_writer: Arc::<World>::clone(world),
        }),
        provisioner: None,
        cadence: Arc::new(Cadence::new(100, Arc::new(WallClock))),
        in_memory_ttl: 60,
    }
}

pub(super) fn no_teams() -> TeamLookup {
    team_lookup(&world(None))
}

pub(super) fn key_team() -> TeamLookup {
    team_lookup(&world(Some(KEY_TEAM)))
}

#[async_trait]
impl TeamCache for World {
    async fn read_team(
        &self,
        _key: &str,
    ) -> Result<Option<LiteLLMTeamTableCachedObj>, TeamCacheError> {
        Ok(self.cached.lock().unwrap().clone())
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
impl TeamStore for World {
    async fn find_team(&self, _team_id: &str, _use_writer: bool) -> StoreAnswer<Option<JsonData>> {
        Ok(self.row.lock().unwrap().clone())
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
impl ObjectPermissionCache for World {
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
        60.0_f64
    }
}

#[async_trait]
impl ObjectPermissionStore for World {
    async fn find_permission(&self, _id: &str) -> Result<Option<JsonData>, PermissionError> {
        Ok(None)
    }
}

pub(super) fn info_fields(response: &KeyInfoResponse) -> BTreeMap<String, JsonData> {
    let JsonData::Object(fields) = &response.info else {
        panic!("GET /key/info's info must be an object");
    };
    fields.clone()
}

pub(super) fn v2_fields(response: &KeyInfoResponse) -> Vec<BTreeMap<String, JsonData>> {
    let JsonData::Array(items) = &response.info else {
        panic!("POST /v2/key/info's info must be an array");
    };
    items
        .iter()
        .map(|item| {
            let JsonData::Object(fields) = item else {
                panic!("every v2 info entry must be an object");
            };
            fields.clone()
        })
        .collect()
}
