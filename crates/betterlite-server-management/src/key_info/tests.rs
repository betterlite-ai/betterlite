#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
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
use rstest::rstest;
use rust_decimal::Decimal;
use sha2::{Digest as _, Sha256};

use super::info::{KeyInfoError, KeyInfoResponse, info, not_found_exception};
use super::source::{KeyInfoRow, KeyInfoSource, KeyInfoSourceError};
use super::spend::{KeySpend, KeySpendError, WindowSpendRequest};
use super::usage::{budget_window_usage, build_budget_limits_usage, window_max_budget};
use super::v2::{dump_or_row, info_v2};
use crate::proxy_request_contracts::key::KeyRequest;

const KEY_TEAM: &str =
    r#"{"team_id":"team-1","members_with_roles":[{"user_id":"member-1","role":"user"}]}"#;

fn json(text: &str) -> JsonData {
    serde_json::from_str(text).unwrap()
}

fn row(text: &str) -> KeyInfoRow {
    let JsonData::Object(fields) = json(text) else {
        panic!("a fake key row must be an object");
    };
    fields
}

fn window(text: &str) -> BTreeMap<String, JsonData> {
    row(text)
}

fn text(value: &str) -> JsonData {
    JsonData::String(value.to_owned())
}

fn sha256(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap()
}

fn caller(role: Option<UserRole>, api_key: Option<&str>, user_id: Option<&str>) -> UserAPIKeyAuth {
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
struct Hours;

impl DurationParser for Hours {
    fn seconds(&self, spec: &str, _now: DateTime<Utc>) -> Option<i64> {
        if spec == "1h" { Some(3_600) } else { None }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RecordedWindow {
    counter_key: String,
    fallback_spend: Decimal,
    max_budget: Option<Decimal>,
    entity_id: String,
    duration: String,
    started: bool,
}

struct FakeSpend {
    windows: Mutex<BTreeMap<String, Decimal>>,
    sequence: Mutex<VecDeque<Decimal>>,
    requests: Mutex<Vec<RecordedWindow>>,
    model: Mutex<BTreeMap<String, ModelBudgetUsage>>,
    model_budgets: Mutex<Vec<BTreeMap<String, JsonData>>>,
    model_hashes: Mutex<Vec<String>>,
}

fn fake_spend() -> FakeSpend {
    FakeSpend {
        windows: Mutex::new(BTreeMap::new()),
        sequence: Mutex::new(VecDeque::new()),
        requests: Mutex::new(Vec::new()),
        model: Mutex::new(BTreeMap::new()),
        model_budgets: Mutex::new(Vec::new()),
        model_hashes: Mutex::new(Vec::new()),
    }
}

impl FakeSpend {
    fn model_usage(spend: Decimal) -> ModelBudgetUsage {
        ModelBudgetUsage {
            current_spend: spend,
            budget_limit: Some(Decimal::from(10_u32)),
            time_period: String::from("1h"),
        }
    }
}

impl KeySpend for FakeSpend {
    async fn window_spend(
        &self,
        request: WindowSpendRequest<'_>,
    ) -> Result<Decimal, KeySpendError> {
        let recorded = RecordedWindow {
            counter_key: request.counter_key.clone(),
            fallback_spend: request.fallback_spend,
            max_budget: request.max_budget,
            entity_id: request.entity_id.to_owned(),
            duration: request.duration.to_owned(),
            started: request.start.is_some(),
        };
        self.requests.lock().unwrap().push(recorded);
        if let Some(next) = self.sequence.lock().unwrap().pop_front() {
            return Ok(next);
        }
        let windows = self.windows.lock().unwrap();
        Ok(windows
            .get(request.counter_key.as_str())
            .copied()
            .unwrap_or(request.fallback_spend))
    }

    async fn model_spend(
        &self,
        api_key_hash: &str,
        model_max_budget: &BTreeMap<String, JsonData>,
    ) -> Result<BTreeMap<String, ModelBudgetUsage>, KeySpendError> {
        self.model_hashes
            .lock()
            .unwrap()
            .push(api_key_hash.to_owned());
        self.model_budgets
            .lock()
            .unwrap()
            .push(model_max_budget.clone());
        Ok(self.model.lock().unwrap().clone())
    }
}

struct FakeSource {
    live: Mutex<Option<KeyInfoRow>>,
    deleted: Mutex<Option<KeyInfoRow>>,
    aliases: Mutex<Vec<KeyInfoRow>>,
    tokens: Mutex<Vec<KeyInfoRow>>,
    live_reads: Mutex<Vec<String>>,
    deleted_reads: Mutex<Vec<Option<String>>>,
    token_reads: Mutex<Vec<Vec<String>>>,
    alias_reads: Mutex<Vec<Vec<String>>>,
    permission: Mutex<Option<JsonData>>,
    attach_count: AtomicUsize,
    fail: AtomicBool,
}

fn fake_source() -> FakeSource {
    FakeSource {
        live: Mutex::new(None),
        deleted: Mutex::new(None),
        aliases: Mutex::new(Vec::new()),
        tokens: Mutex::new(Vec::new()),
        live_reads: Mutex::new(Vec::new()),
        deleted_reads: Mutex::new(Vec::new()),
        token_reads: Mutex::new(Vec::new()),
        alias_reads: Mutex::new(Vec::new()),
        permission: Mutex::new(None),
        attach_count: AtomicUsize::new(0),
        fail: AtomicBool::new(false),
    }
}

impl KeyInfoSource for FakeSource {
    async fn find_live(&self, hashed_key: &str) -> Result<Option<KeyInfoRow>, KeyInfoSourceError> {
        self.live_reads.lock().unwrap().push(hashed_key.to_owned());
        if self.fail.load(Ordering::SeqCst) {
            let error = serde_json::from_str::<JsonData>("{").unwrap_err();
            return Err(KeyInfoSourceError::Row(error));
        }
        Ok(self.live.lock().unwrap().clone())
    }

    async fn find_deleted(
        &self,
        hashed_key: Option<&str>,
    ) -> Result<Option<KeyInfoRow>, KeyInfoSourceError> {
        self.deleted_reads
            .lock()
            .unwrap()
            .push(hashed_key.map(str::to_owned));
        Ok(self.deleted.lock().unwrap().clone())
    }

    async fn find_by_aliases(
        &self,
        aliases: &[String],
    ) -> Result<Vec<KeyInfoRow>, KeyInfoSourceError> {
        self.alias_reads.lock().unwrap().push(aliases.to_vec());
        Ok(self.aliases.lock().unwrap().clone())
    }

    async fn find_by_tokens(
        &self,
        tokens: &[String],
    ) -> Result<Vec<KeyInfoRow>, KeyInfoSourceError> {
        self.token_reads.lock().unwrap().push(tokens.to_vec());
        Ok(self.tokens.lock().unwrap().clone())
    }

    async fn attach_object_permission(
        &self,
        row: &mut KeyInfoRow,
    ) -> Result<(), KeyInfoSourceError> {
        self.attach_count.fetch_add(1, Ordering::SeqCst);
        if let Some(value) = self.permission.lock().unwrap().clone() {
            row.insert(String::from("object_permission"), value);
        }
        Ok(())
    }
}

// the team table behind get_team_object, read through the store on every lookup
struct World {
    cached: Mutex<Option<LiteLLMTeamTableCachedObj>>,
    row: Mutex<Option<JsonData>>,
}

fn world(team_row: Option<&str>) -> Arc<World> {
    Arc::new(World {
        cached: Mutex::new(None),
        row: Mutex::new(team_row.map(json)),
    })
}

fn team_lookup(world: &Arc<World>) -> TeamLookup {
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

fn no_teams() -> TeamLookup {
    team_lookup(&world(None))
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

fn info_fields(response: &KeyInfoResponse) -> BTreeMap<String, JsonData> {
    let JsonData::Object(fields) = &response.info else {
        panic!("GET /key/info's info must be an object");
    };
    fields.clone()
}

fn v2_fields(response: &KeyInfoResponse) -> Vec<BTreeMap<String, JsonData>> {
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

fn key_request(keys: Option<&[&str]>, aliases: Option<&[&str]>) -> KeyRequest {
    KeyRequest {
        keys: keys.map(|values| values.iter().map(|value| (*value).to_owned()).collect()),
        key_aliases: aliases.map(|values| values.iter().map(|value| (*value).to_owned()).collect()),
    }
}

#[tokio::test]
async fn info_default_key() {
    let source = fake_source();
    let hashed = sha256("sk-caller");
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1"}}"#
    )));
    let spend = fake_spend();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-caller"),
        Some("owner-1"),
    );
    let durations = Hours;
    let response = info(&source, &spend, &auth, None, &no_teams(), now(), &durations)
        .await
        .unwrap();
    assert_eq!(*source.live_reads.lock().unwrap(), [hashed.clone()]);
    assert_eq!(response.key, text(&hashed));
    let info = info_fields(&response);
    assert!(!info.contains_key("token"));
    assert_eq!(info.get("status"), Some(&text("active")));
    assert_eq!(info.get("user_id"), Some(&text("owner-1")));
    assert!(source.deleted_reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn info_empty_key() {
    let source = fake_source();
    let hashed = sha256("sk-caller");
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1"}}"#
    )));
    let spend = fake_spend();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-caller"),
        Some("owner-1"),
    );
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        Some(""),
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(*source.live_reads.lock().unwrap(), [hashed.clone()]);
    assert_eq!(response.key, text(&hashed));
}

#[rstest]
#[case::raw_sk("sk-target", sha256("sk-target"))]
#[case::stored_hash(&sha256("sk-target"), sha256("sk-target"))]
#[case::opaque("opaque-token", String::from("opaque-token"))]
#[tokio::test]
async fn info_prefix_normalization(#[case] query: &str, #[case] expected_hash: String) {
    let source = fake_source();
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{expected_hash}","user_id":"owner-1"}}"#
    )));
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        Some(query),
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(*source.live_reads.lock().unwrap(), [expected_hash]);
    assert_eq!(response.key, text(query));
}

#[tokio::test]
async fn info_latest_archive() {
    let source = fake_source();
    let hashed = sha256("sk-gone");
    *source.deleted.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1","deleted_at":"2026-01-01T00:00:00Z","deleted_by":"admin-1"}}"#
    )));
    let spend = fake_spend();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-gone"),
        Some("owner-1"),
    );
    let durations = Hours;
    let response = info(&source, &spend, &auth, None, &no_teams(), now(), &durations)
        .await
        .unwrap();
    assert_eq!(
        *source.deleted_reads.lock().unwrap(),
        [Some(hashed.clone())]
    );
    let info = info_fields(&response);
    assert_eq!(info.get("status"), Some(&text("deleted")));
    assert_eq!(info.get("deleted_by"), Some(&text("admin-1")));
    assert!(!info.contains_key("token"));
}

#[tokio::test]
async fn info_live_precedes_archive() {
    let source = fake_source();
    let hashed = sha256("sk-live");
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1"}}"#
    )));
    *source.deleted.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1","deleted_at":"2026-01-01T00:00:00Z"}}"#
    )));
    let spend = fake_spend();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-live"),
        Some("owner-1"),
    );
    let durations = Hours;
    let response = info(&source, &spend, &auth, None, &no_teams(), now(), &durations)
        .await
        .unwrap();
    assert!(source.deleted_reads.lock().unwrap().is_empty());
    assert_eq!(info_fields(&response).get("status"), Some(&text("active")));
}

#[rstest]
#[case::active(None, Some("2030-01-01T00:00:00Z"), "active")]
#[case::expired(None, Some("2020-01-01T00:00:00Z"), "expired")]
#[case::revoked(Some(true), Some("2020-01-01T00:00:00Z"), "revoked")]
#[tokio::test]
async fn info_status_and_permission(
    #[case] blocked: Option<bool>,
    #[case] expires: Option<&str>,
    #[case] expected: &str,
) {
    let source = fake_source();
    *source.permission.lock().unwrap() = Some(json(r#"{"id":"perm-1"}"#));
    let hashed = sha256("sk-live");
    let blocked = blocked.map_or(String::from("null"), |value| value.to_string());
    let expires = expires.map_or(String::from("null"), |value| format!("\"{value}\""));
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1","blocked":{blocked},"expires":{expires}}}"#
    )));
    let spend = fake_spend();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-live"),
        Some("owner-1"),
    );
    let durations = Hours;
    let response = info(&source, &spend, &auth, None, &no_teams(), now(), &durations)
        .await
        .unwrap();
    let info = info_fields(&response);
    assert_eq!(info.get("status"), Some(&text(expected)));
    assert_eq!(
        info.get("object_permission"),
        Some(&json(r#"{"id":"perm-1"}"#))
    );
    assert_eq!(source.attach_count.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn info_request_key_echo() {
    let source = fake_source();
    let hashed = sha256("sk-target");
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1"}}"#
    )));
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        Some("sk-target"),
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(response.key, text("sk-target"));
    assert_eq!(*source.live_reads.lock().unwrap(), [hashed]);
}

#[rstest]
#[case::admin(UserRole::ProxyAdmin)]
#[case::viewer(UserRole::ProxyAdminViewer)]
#[tokio::test]
async fn info_admin_viewer(#[case] role: UserRole) {
    let source = fake_source();
    *source.live.lock().unwrap() = Some(row(
        r#"{"token":"hash-other","user_id":"owner-1","team_id":"team-1"}"#,
    ));
    let spend = fake_spend();
    let auth = caller(Some(role), Some("sk-admin"), Some("admin-user"));
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        Some("hash-other"),
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(response.key, text("hash-other"));
}

#[tokio::test]
async fn info_exact_key() {
    let source = fake_source();
    let hashed = sha256("sk-caller");
    *source.live.lock().unwrap() = Some(row(&format!(
        r#"{{"token":"{hashed}","user_id":"owner-1"}}"#
    )));
    let spend = fake_spend();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-caller"),
        Some("outsider"),
    );
    let durations = Hours;
    info(&source, &spend, &auth, None, &no_teams(), now(), &durations)
        .await
        .unwrap();
}

#[tokio::test]
async fn info_same_owner() {
    let source = fake_source();
    *source.live.lock().unwrap() = Some(row(r#"{"token":"hash-owned","user_id":"owner-1"}"#));
    let spend = fake_spend();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-outsider"),
        Some("owner-1"),
    );
    let durations = Hours;
    info(
        &source,
        &spend,
        &auth,
        Some("hash-owned"),
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn info_null_owner_equality() {
    let source = fake_source();
    *source.live.lock().unwrap() = Some(row(r#"{"token":"hash-keyless","user_id":null}"#));
    let spend = fake_spend();
    let auth = caller(Some(UserRole::InternalUser), Some("sk-outsider"), None);
    let durations = Hours;
    info(
        &source,
        &spend,
        &auth,
        Some("hash-keyless"),
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn info_team_member() {
    let source = fake_source();
    *source.live.lock().unwrap() = Some(row(
        r#"{"token":"hash-team","user_id":"owner-1","team_id":"team-1"}"#,
    ));
    let spend = fake_spend();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-member"),
        Some("member-1"),
    );
    let durations = Hours;
    info(
        &source,
        &spend,
        &auth,
        Some("hash-team"),
        &team_lookup(&world(Some(KEY_TEAM))),
        now(),
        &durations,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn info_unrelated_denied() {
    let source = fake_source();
    *source.live.lock().unwrap() = Some(row(r#"{"token":"hash-personal","user_id":"owner-1"}"#));
    let spend = fake_spend();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-outsider"),
        Some("outsider"),
    );
    let durations = Hours;
    let error = info(
        &source,
        &spend,
        &auth,
        Some("hash-personal"),
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "You are not allowed to access this key's info. Your role=internal_user"
    );
    assert!(matches!(error, KeyInfoError::Forbidden { .. }));
}

#[tokio::test]
async fn info_missing_error_shape() {
    let source = fake_source();
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let error = info(
        &source,
        &spend,
        &auth,
        Some("hash-missing"),
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, KeyInfoError::NotFound));
    assert_eq!(error.to_string(), "Key not found in database");
    let exception = not_found_exception();
    assert_eq!(exception.message, "Key not found in database");
    assert_eq!(exception.error_type, "not_found_error");
    assert_eq!(exception.param.as_deref(), Some("key"));
    assert_eq!(exception.code, "404");
}

#[tokio::test]
async fn info_database_error_shape() {
    let source = fake_source();
    source.fail.store(true, Ordering::SeqCst);
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let error = info(
        &source,
        &spend,
        &auth,
        Some("hash-broken"),
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap_err();
    assert!(matches!(error, KeyInfoError::Source(_)));
    assert_eq!(error.to_string(), "the key lookup failed");
}

#[tokio::test]
async fn v2_aliases_only() {
    let source = fake_source();
    *source.aliases.lock().unwrap() = vec![row(
        r#"{"token":"hash-alias","user_id":"owner-1","key_alias":"alias-a"}"#,
    )];
    *source.tokens.lock().unwrap() = vec![row(
        r#"{"token":"hash-alias","user_id":"owner-1","key_alias":"alias-a"}"#,
    )];
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let request = key_request(None, Some(&["alias-a"]));
    let response = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(response.key, JsonData::Null);
    assert_eq!(
        *source.alias_reads.lock().unwrap(),
        [vec![String::from("alias-a")]]
    );
    assert_eq!(
        *source.token_reads.lock().unwrap(),
        [vec![String::from("hash-alias")]]
    );
    let entries = v2_fields(&response);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].get("key_alias"), Some(&text("alias-a")));
    assert!(!entries[0].contains_key("token"));
}

#[tokio::test]
async fn v2_keys_plus_aliases() {
    let source = fake_source();
    *source.aliases.lock().unwrap() = vec![row(
        r#"{"token":"hash-two","user_id":"owner-1","key_alias":"alias-b"}"#,
    )];
    let hashed_one = sha256("sk-one");
    *source.tokens.lock().unwrap() = vec![row(&format!(
        r#"{{"token":"{hashed_one}","user_id":"owner-1"}}"#
    ))];
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let request = key_request(Some(&["sk-one"]), Some(&["alias-b"]));
    let response = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(response.key, JsonData::Array(vec![text("sk-one")]));
    assert_eq!(
        *source.token_reads.lock().unwrap(),
        [vec![hashed_one, String::from("hash-two")]]
    );
}

#[tokio::test]
async fn v2_unknown_alias_no_unbounded_query() {
    let source = fake_source();
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let request = key_request(None, Some(&["unknown"]));
    let response = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(response.key, JsonData::Null);
    assert_eq!(response.info, JsonData::Array(Vec::new()));
    assert!(source.token_reads.lock().unwrap().is_empty());
    assert_eq!(
        *source.alias_reads.lock().unwrap(),
        [vec![String::from("unknown")]]
    );
}

#[tokio::test]
async fn v2_missing_rows_empty() {
    let source = fake_source();
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let request = key_request(Some(&["sk-a"]), None);
    let response = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(response.key, JsonData::Array(vec![text("sk-a")]));
    assert_eq!(response.info, JsonData::Array(Vec::new()));
    assert_eq!(*source.token_reads.lock().unwrap(), [vec![sha256("sk-a")]]);
}

#[tokio::test]
async fn v2_foreign_rows_filtered() {
    let source = fake_source();
    *source.tokens.lock().unwrap() = vec![
        row(r#"{"token":"hash-mine","user_id":"owner-1"}"#),
        row(r#"{"token":"hash-other","user_id":"owner-2"}"#),
    ];
    let spend = fake_spend();
    let auth = caller(
        Some(UserRole::InternalUser),
        Some("sk-caller"),
        Some("owner-1"),
    );
    let durations = Hours;
    let request = key_request(Some(&["hash-mine", "hash-other"]), None);
    let response = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    let entries = v2_fields(&response);
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].get("user_id"), Some(&text("owner-1")));
}

struct Unwritable;

impl serde::Serialize for Unwritable {
    fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        Err(<S::Error as serde::ser::Error>::custom("unwritable"))
    }
}

#[test]
fn v2_dump_fallback() {
    let raw = row(r#"{"token":"hash-1","legacy_field":true}"#);
    let dumped = dump_or_row(&Unwritable, raw.clone());
    assert_eq!(dumped, raw);
    assert_eq!(dumped.get("legacy_field"), Some(&JsonData::Bool(true)));
}

#[tokio::test]
async fn v2_projection_difference() {
    let source = fake_source();
    *source.permission.lock().unwrap() = Some(json(r#"{"id":"perm-1"}"#));
    *source.live.lock().unwrap() = Some(row(r#"{"token":"hash-live","user_id":"owner-1"}"#));
    *source.tokens.lock().unwrap() = vec![row(r#"{"token":"hash-live","user_id":"owner-1"}"#)];
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let request = key_request(Some(&["hash-live"]), None);
    let v2 = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    let entries = v2_fields(&v2);
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].contains_key("status"));
    assert!(!entries[0].contains_key("object_permission"));
    assert_eq!(source.attach_count.load(Ordering::SeqCst), 0);
    let get = info(
        &source,
        &spend,
        &auth,
        Some("hash-live"),
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    let fields = info_fields(&get);
    assert_eq!(fields.get("status"), Some(&text("active")));
    assert!(fields.contains_key("object_permission"));
    assert_eq!(source.attach_count.load(Ordering::SeqCst), 1);
}

#[rstest]
#[case::relation_fallback(
    r#"{"token":"hash-model","user_id":"owner-1","litellm_budget_table":{"model_max_budget":{"gpt-4":{"max_budget":10,"budget_duration":"1h"}}}}"#,
    "gpt-4"
)]
#[case::row_wins(
    r#"{"token":"hash-model","user_id":"owner-1","model_max_budget":{"gpt-3.5":{"max_budget":5,"budget_duration":"1h"}},"litellm_budget_table":{"model_max_budget":{"gpt-4":{"max_budget":10,"budget_duration":"1h"}}}}"#,
    "gpt-3.5"
)]
#[tokio::test]
async fn model_budget_relation_fallback(#[case] live: &str, #[case] model: &str) {
    let source = fake_source();
    *source.live.lock().unwrap() = Some(row(live));
    let spend = fake_spend();
    spend.model.lock().unwrap().insert(
        String::from("gpt-4"),
        FakeSpend::model_usage(Decimal::new(5, 1)),
    );
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        Some("hash-model"),
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(
        *spend.model_hashes.lock().unwrap(),
        [String::from("hash-model")]
    );
    let budgets = spend.model_budgets.lock().unwrap();
    assert_eq!(budgets.len(), 1);
    assert_eq!(
        budgets[0].keys().cloned().collect::<Vec<String>>(),
        [String::from(model)]
    );
    let info = info_fields(&response);
    assert!(info.contains_key("model_max_budget_usage"));
}

#[rstest]
#[case::float(r#"{"max_budget":1.5}"#, Some(Decimal::new(15, 1)))]
#[case::integer(r#"{"max_budget":2}"#, Some(Decimal::from(2_u32)))]
#[case::numeric_string(r#"{"max_budget":"2.5"}"#, Some(Decimal::new(25, 1)))]
#[case::exponent_string(r#"{"max_budget":"1e3"}"#, Some(Decimal::from(1_000_u32)))]
#[case::true_is_one(r#"{"max_budget":true}"#, Some(Decimal::from(1_u32)))]
#[case::false_is_zero(r#"{"max_budget":false}"#, Some(Decimal::ZERO))]
#[case::absent(r#"{}"#, None)]
#[case::null(r#"{"max_budget":null}"#, None)]
#[case::unparsable(r#"{"max_budget":"abc"}"#, None)]
#[case::list(r#"{"max_budget":[1]}"#, None)]
fn window_budget_coercion(#[case] window_text: &str, #[case] expected: Option<Decimal>) {
    assert_eq!(window_max_budget(&window(window_text)), expected);
}

#[tokio::test]
async fn window_counter_arguments() {
    let spend = fake_spend();
    spend.windows.lock().unwrap().insert(
        String::from("spend:key:hash-1:window:1h"),
        Decimal::new(15, 1),
    );
    let durations = Hours;
    let usage = budget_window_usage(
        &spend,
        &window(r#"{"budget_duration":"1h","max_budget":5}"#),
        "hash-1",
        now(),
        &durations,
    )
    .await
    .unwrap();
    let (duration, entry) = usage.unwrap();
    assert_eq!(duration, "1h");
    assert_eq!(entry, json("1.5"));
    let requests = spend.requests.lock().unwrap();
    assert_eq!(
        *requests,
        [RecordedWindow {
            counter_key: String::from("spend:key:hash-1:window:1h"),
            fallback_spend: Decimal::ZERO,
            max_budget: Some(Decimal::from(5_u32)),
            entity_id: String::from("hash-1"),
            duration: String::from("1h"),
            started: true,
        }]
    );
}

#[tokio::test]
async fn window_usage_rounding() {
    let spend = fake_spend();
    spend.windows.lock().unwrap().insert(
        String::from("spend:key:hash-1:window:1h"),
        Decimal::new(12_345_678, 7),
    );
    let durations = Hours;
    let usage = build_budget_limits_usage(
        &spend,
        Some(&json(r#"[{"budget_duration":"1h","max_budget":10}]"#)),
        "hash-1",
        now(),
        &durations,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(usage.get("1h"), Some(&json("1.2346")));
}

#[tokio::test]
async fn window_empty_vs_invalid_duration() {
    let spend = fake_spend();
    let durations = Hours;
    let empty = build_budget_limits_usage(
        &spend,
        Some(&json(
            r#"[{"budget_duration":"","max_budget":1},{"budget_duration":7}]"#,
        )),
        "hash-1",
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(empty, Some(BTreeMap::new()));
    assert!(spend.requests.lock().unwrap().is_empty());
    let invalid = build_budget_limits_usage(
        &spend,
        Some(&json(r#"[{"budget_duration":"fortnight","max_budget":1}]"#)),
        "hash-1",
        now(),
        &durations,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(invalid.contains_key("fortnight"));
    let requests = spend.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].started);
}

#[tokio::test]
async fn window_duplicate_duration_last() {
    let spend = fake_spend();
    spend
        .sequence
        .lock()
        .unwrap()
        .extend([Decimal::new(1, 1), Decimal::new(2, 1)]);
    let durations = Hours;
    let usage = build_budget_limits_usage(
        &spend,
        Some(&json(
            r#"[{"budget_duration":"1h","max_budget":1},{"budget_duration":"1h","max_budget":2}]"#,
        )),
        "hash-1",
        now(),
        &durations,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(usage.get("1h"), Some(&json("0.2")));
    assert_eq!(spend.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn v2_missing_token_omits_usage() {
    let source = fake_source();
    *source.tokens.lock().unwrap() = vec![row(
        r#"{"token":null,"user_id":"owner-1","model_max_budget":{"gpt-4":{"max_budget":10,"budget_duration":"1h"}},"budget_limits":[{"budget_duration":"1h","max_budget":10}]}"#,
    )];
    let spend = fake_spend();
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let request = key_request(Some(&["hash-null"]), None);
    let response = info_v2(
        &source,
        &spend,
        &auth,
        &request,
        &no_teams(),
        now(),
        &durations,
    )
    .await
    .unwrap();
    let entries = v2_fields(&response);
    assert_eq!(entries.len(), 1);
    assert!(!entries[0].contains_key("model_max_budget_usage"));
    assert!(!entries[0].contains_key("budget_limits_usage"));
    assert!(spend.model_hashes.lock().unwrap().is_empty());
    assert!(spend.requests.lock().unwrap().is_empty());
}
