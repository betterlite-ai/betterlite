use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::key_user_writes::hash::hash_token;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_postgres_fixture::connection::PostgresFixture;
use betterlite_postgres_fixture::sql::BASELINE;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::key_fields::policy::PolicyRequestBody;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use chrono::{DateTime, Utc};
use clap::Parser;
use deadpool_postgres::{Client, Manager, Pool};
use secrecy::{ExposeSecret as _, SecretString};
use tokio_postgres::NoTls;

use crate::access_group_sync::key::KeyAccessGroupUpdate;
use crate::key_archive::clock::ArchiveClock;
use crate::key_events::types::{KeyEventCaller, RotatedEvent};
use crate::key_patch_fields::Row;
use crate::key_regenerate::fixtures::{DELETED_TABLE_SQL, DEPRECATED_TABLE_SQL, TOKEN_ALTERS_SQL};
use crate::key_rotation_write::effects::RotationEffects;
use crate::key_rotation_write::error::RotationError;
use crate::key_rotation_write::service::RotationTime;
use crate::key_rotation_write::token::{CustomKeyPolicy, RandomSource, TokenError};
use crate::key_rotation_write::writes::{
    archive_old_key, update_token as write_token, upsert_deprecated_key,
};

const OLD_KEY: &str = "sk-old-key-0123456789abcdef";

// the stored key row names org-1 and team-1; the path target hashes back to the stored token
const STORED_ROW: &str = r#"{
    "token": "sk-stored-placeholder",
    "key_name": "sk-...cdef",
    "key_alias": "primary",
    "user_id": "user-1",
    "team_id": "team-1",
    "org_id": "org-1",
    "metadata": {"tier": "gold"},
    "access_group_ids": ["group-1"],
    "object_permission_id": "perm-old"
}"#;

#[must_use]
pub(crate) fn old_hash() -> String {
    hash_token(OLD_KEY)
}

#[must_use]
pub(crate) fn existing_row() -> LiteLLMVerificationToken {
    let mut row: LiteLLMVerificationToken =
        serde_json::from_str(STORED_ROW).expect("the stored key row parses");
    row.token = Some(SecretString::from(old_hash()));
    row
}

pub(crate) struct TestPolicy;

impl CustomKeyPolicy for TestPolicy {
    fn check(&self, _new_key: Option<&SecretString>) -> Result<(), TokenError> {
        Ok(())
    }
}

pub(crate) struct FixedRandom {
    pub(crate) byte: u8,
}

impl RandomSource for FixedRandom {
    fn fill(&self, bytes: &mut [u8]) -> Result<(), getrandom::Error> {
        bytes.fill(self.byte);
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Recorder {
    names: Mutex<Vec<&'static str>>,
    queued_changed_by: Mutex<Option<String>>,
}

impl Recorder {
    fn note(&self, name: &'static str) {
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name);
    }

    #[must_use]
    pub(crate) fn names(&self) -> Vec<&'static str> {
        self.names
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub(crate) fn queued_changed_by(&self) -> Option<String> {
        self.queued_changed_by
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn echo(data: &BTreeMap<String, JsonData>) -> BTreeMap<String, JsonData> {
    let mut row = BTreeMap::new();
    if let Some(token) = data.get("token") {
        row.insert(String::from("token"), token.clone());
    }
    if let Some(name) = data.get("key_name") {
        row.insert(String::from("key_name"), name.clone());
    }
    row
}

#[async_trait]
impl RotationEffects for Recorder {
    async fn organization(&self, _organization_id: &str) -> Result<(), RotationError> {
        self.note("organization");
        Ok(())
    }

    async fn output_token_estimates(
        &self,
        _data: &RegenerateKeyRequest,
        _existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError> {
        self.note("output_token_estimates");
        Ok(())
    }

    async fn batch_limits(
        &self,
        _data: &RegenerateKeyRequest,
        _existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError> {
        self.note("batch_limits");
        Ok(())
    }

    async fn end_user_budget(
        &self,
        _requested: Option<&str>,
        _existing: Option<&str>,
    ) -> Result<(), RotationError> {
        self.note("end_user_budget");
        Ok(())
    }

    async fn update_hook(&self, _request: &UpdateKeyRequest) -> Result<(), RotationError> {
        self.note("update_hook");
        Ok(())
    }

    async fn prepare(
        &self,
        _request: &UpdateKeyRequest,
        _existing: &LiteLLMVerificationToken,
        _time: &RotationTime<'_>,
    ) -> Result<Row, RotationError> {
        self.note("prepare");
        Ok(Row::new())
    }

    fn validate_alias(&self, _alias: Option<&str>) -> Result<(), RotationError> {
        self.note("validate_alias");
        Ok(())
    }

    async fn unified_policy(
        &self,
        _existing: &LiteLLMVerificationToken,
        _patch: &Row,
        _body: PolicyRequestBody,
    ) -> Result<(), RotationError> {
        self.note("unified_policy");
        Ok(())
    }

    async fn object_permission(
        &self,
        _patch: &mut Row,
        _existing_id: Option<&str>,
    ) -> Result<Option<String>, RotationError> {
        self.note("object_permission");
        Ok(Some(String::from("perm-new")))
    }

    async fn jwt_mapping_keys(&self, _old_hash: &str) -> Result<Vec<String>, RotationError> {
        self.note("jwt_mapping_keys");
        Ok(vec![String::from("jwt-key")])
    }

    async fn archive(
        &self,
        _old: &LiteLLMVerificationToken,
        _caller: &CallerIdentity,
        _changed_by: Option<&str>,
    ) -> Result<(), RotationError> {
        self.note("archive");
        Ok(())
    }

    async fn deprecated(
        &self,
        _old_hash: &str,
        _new_hash: &str,
        _revoke_at: DateTime<Utc>,
    ) -> Result<(), RotationError> {
        self.note("deprecated");
        Ok(())
    }

    async fn update_token(
        &self,
        _old_hash: &str,
        data: &BTreeMap<String, JsonData>,
    ) -> Result<Option<BTreeMap<String, JsonData>>, RotationError> {
        self.note("update_token");
        Ok(Some(echo(data)))
    }

    async fn invalidate_permissions(&self, _ids: [Option<String>; 2]) {
        self.note("invalidate_permissions");
    }

    async fn delete_key_cache(&self, _hashed_key: &str) {
        self.note("delete_key_cache");
    }

    async fn evict_mappings(&self, _keys: &[String]) {
        self.note("evict_mappings");
    }

    async fn sync_groups(
        &self,
        _previous: &str,
        _new: &str,
        _update: Option<KeyAccessGroupUpdate<'_>>,
        _existing: Option<&[String]>,
    ) -> Result<(), RotationError> {
        self.note("sync_groups");
        Ok(())
    }

    fn queue_rotated(
        &self,
        _event: RotatedEvent,
        _caller: KeyEventCaller,
        changed_by: Option<&str>,
    ) {
        self.note("queue_rotated");
        *self
            .queued_changed_by
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = changed_by.map(str::to_owned);
    }
}

pub(crate) struct FixedArchiveClock {
    pub(crate) instant: DateTime<Utc>,
}

impl ArchiveClock for FixedArchiveClock {
    fn now(&self) -> DateTime<Utc> {
        self.instant
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    UpdateColumn,
}

// the write half of the operation against Postgres; the pre-write effects answer like their defaults
pub(crate) struct DbEffects {
    store: PostgresStore,
    clock: FixedArchiveClock,
    pub(crate) failure: Option<Failure>,
}

impl DbEffects {
    pub(crate) fn new(store: PostgresStore, now: DateTime<Utc>) -> Self {
        Self {
            store,
            clock: FixedArchiveClock { instant: now },
            failure: None,
        }
    }
}

#[async_trait]
impl RotationEffects for DbEffects {
    async fn organization(&self, _organization_id: &str) -> Result<(), RotationError> {
        Ok(())
    }

    async fn output_token_estimates(
        &self,
        _data: &RegenerateKeyRequest,
        _existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError> {
        Ok(())
    }

    async fn batch_limits(
        &self,
        _data: &RegenerateKeyRequest,
        _existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError> {
        Ok(())
    }

    async fn end_user_budget(
        &self,
        _requested: Option<&str>,
        _existing: Option<&str>,
    ) -> Result<(), RotationError> {
        Ok(())
    }

    async fn update_hook(&self, _request: &UpdateKeyRequest) -> Result<(), RotationError> {
        Ok(())
    }

    async fn prepare(
        &self,
        _request: &UpdateKeyRequest,
        _existing: &LiteLLMVerificationToken,
        _time: &RotationTime<'_>,
    ) -> Result<Row, RotationError> {
        Ok(Row::new())
    }

    fn validate_alias(&self, _alias: Option<&str>) -> Result<(), RotationError> {
        Ok(())
    }

    async fn unified_policy(
        &self,
        _existing: &LiteLLMVerificationToken,
        _patch: &Row,
        _body: PolicyRequestBody,
    ) -> Result<(), RotationError> {
        Ok(())
    }

    async fn object_permission(
        &self,
        _patch: &mut Row,
        _existing_id: Option<&str>,
    ) -> Result<Option<String>, RotationError> {
        Ok(Some(String::from("perm-new")))
    }

    async fn jwt_mapping_keys(&self, _old_hash: &str) -> Result<Vec<String>, RotationError> {
        Ok(vec![String::from("jwt-key")])
    }

    async fn archive(
        &self,
        old: &LiteLLMVerificationToken,
        caller: &CallerIdentity,
        changed_by: Option<&str>,
    ) -> Result<(), RotationError> {
        archive_old_key(&self.store, old, caller, changed_by, &self.clock)
            .await
            .map_err(RotationError::from)
    }

    async fn deprecated(
        &self,
        old_hash: &str,
        new_hash: &str,
        revoke_at: DateTime<Utc>,
    ) -> Result<(), RotationError> {
        upsert_deprecated_key(&self.store, old_hash, new_hash, revoke_at)
            .await
            .map_err(RotationError::from)
    }

    async fn update_token(
        &self,
        old_hash: &str,
        data: &BTreeMap<String, JsonData>,
    ) -> Result<Option<BTreeMap<String, JsonData>>, RotationError> {
        let mut written = data.clone();
        if self.failure == Some(Failure::UpdateColumn) {
            written.insert(
                String::from("not_a_column"),
                JsonData::String(String::from("boom")),
            );
        }
        write_token(&self.store, old_hash, &written)
            .await
            .map_err(RotationError::from)
    }

    async fn invalidate_permissions(&self, _ids: [Option<String>; 2]) {}

    async fn delete_key_cache(&self, _hashed_key: &str) {}

    async fn evict_mappings(&self, _keys: &[String]) {}

    async fn sync_groups(
        &self,
        _previous: &str,
        _new: &str,
        _update: Option<KeyAccessGroupUpdate<'_>>,
        _existing: Option<&[String]>,
    ) -> Result<(), RotationError> {
        Ok(())
    }

    fn queue_rotated(
        &self,
        _event: RotatedEvent,
        _caller: KeyEventCaller,
        _changed_by: Option<&str>,
    ) {
    }
}

#[derive(Parser)]
struct Environment {
    #[arg(long, env = "POSTGRES_TEST_URL")]
    url: Option<String>,
}

pub(crate) struct TestDatabase {
    fixture: PostgresFixture,
    pool: Pool,
}

impl TestDatabase {
    pub(crate) async fn start() -> Self {
        let url = Environment::parse_from(["key-regenerate-tests"])
            .url
            .map(SecretString::from);
        let statements = vec![
            BASELINE.to_owned(),
            TOKEN_ALTERS_SQL.to_owned(),
            DEPRECATED_TABLE_SQL.to_owned(),
            DELETED_TABLE_SQL.to_owned(),
        ];
        let fixture = PostgresFixture::provision_with_statements(url.as_ref(), statements)
            .resolve()
            .await
            .expect("a Postgres database fixture");
        let config = fixture
            .options
            .url
            .expose_secret()
            .parse()
            .expect("the fixture URL parses");
        let pool = Pool::builder(Manager::new(config, NoTls))
            .max_size(4)
            .build()
            .expect("the fixture pool builds");
        Self { fixture, pool }
    }

    #[must_use]
    pub(crate) fn store(&self) -> PostgresStore {
        PostgresStore {
            pool: Some(self.pool.clone()),
        }
    }

    pub(crate) async fn client(&self) -> Client {
        self.pool.get().await.expect("a fixture connection")
    }

    pub(crate) async fn close(self) {
        self.pool.close();
        self.fixture
            .close_async()
            .await
            .expect("the fixture closes");
    }
}
