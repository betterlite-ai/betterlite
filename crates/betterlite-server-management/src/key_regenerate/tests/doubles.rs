use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::stores::RoutedStores;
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

use super::fixtures::{DELETED_TABLE_SQL, DEPRECATED_TABLE_SQL, TOKEN_ALTERS_SQL};
use crate::access_group_sync::key::KeyAccessGroupUpdate;
use crate::key_events::types::{KeyEventCaller, RotatedEvent};
use crate::key_patch_fields::Row;
use crate::key_rotation_write::effects::RotationEffects;
use crate::key_rotation_write::error::{RotationError, TokenError};
use crate::key_rotation_write::service::RotationTime;
use crate::key_rotation_write::token::{CustomKeyPolicy, RandomSource};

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
    pub(crate) fn note(&self, name: &'static str) {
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

// RotationEffects fixes each effect's return type; clippy's unnecessary_wraps exempts trait impls.
trait RecordEffect {
    fn record(&self, effect: &'static str) -> Result<(), RotationError>;
}

impl RecordEffect for Recorder {
    fn record(&self, effect: &'static str) -> Result<(), RotationError> {
        self.note(effect);
        Ok(())
    }
}

#[async_trait]
impl RotationEffects for Recorder {
    async fn organization(&self, _organization_id: &str) -> Result<(), RotationError> {
        self.record("organization")
    }

    async fn output_token_estimates(
        &self,
        _data: &RegenerateKeyRequest,
        _existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError> {
        self.record("output_token_estimates")
    }

    async fn batch_limits(
        &self,
        _data: &RegenerateKeyRequest,
        _existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError> {
        self.record("batch_limits")
    }

    async fn end_user_budget(
        &self,
        _requested: Option<&str>,
        _existing: Option<&str>,
    ) -> Result<(), RotationError> {
        self.record("end_user_budget")
    }

    async fn update_hook(&self, _request: &UpdateKeyRequest) -> Result<(), RotationError> {
        self.record("update_hook")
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
        self.record("validate_alias")
    }

    async fn unified_policy(
        &self,
        _existing: &LiteLLMVerificationToken,
        _patch: &Row,
        _body: PolicyRequestBody,
    ) -> Result<(), RotationError> {
        self.record("unified_policy")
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
        self.record("archive")
    }

    async fn deprecated(
        &self,
        _old_hash: &str,
        _new_hash: &str,
        _revoke_at: DateTime<Utc>,
    ) -> Result<(), RotationError> {
        self.record("deprecated")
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
        self.record("sync_groups")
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

// the four team columns the team lookup selects, which the fixture's baseline team table predates
const TEAM_COLUMNS: &str = r#"ALTER TABLE "LiteLLM_TeamTable"
    ADD COLUMN IF NOT EXISTS "team_member_permissions" TEXT[] DEFAULT ARRAY[]::TEXT[],
    ADD COLUMN IF NOT EXISTS "access_group_ids" TEXT[] DEFAULT ARRAY[]::TEXT[],
    ADD COLUMN IF NOT EXISTS "policies" TEXT[] DEFAULT ARRAY[]::TEXT[],
    ADD COLUMN IF NOT EXISTS "default_team_member_models" TEXT[] DEFAULT ARRAY[]::TEXT[]"#;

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
            TEAM_COLUMNS.to_owned(),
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

    // the team lookup reads prisma_client.db; one fixture database stands for both sides
    #[must_use]
    pub(crate) fn stores(&self) -> RoutedStores {
        RoutedStores::writer_only(Arc::new(self.store()))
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
