use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_db::postgres_store::session::PostgresStore;
use chrono::{DateTime, Utc};

use crate::access_group_sync::key::KeyAccessGroupUpdate;
use crate::key_archive::clock::ArchiveClock;
use crate::key_events::types::{KeyEventCaller, RotatedEvent};
use crate::key_patch_fields::Row;
use crate::key_rotation_write::effects::RotationEffects;
use crate::key_rotation_write::error::RotationError;
use crate::key_rotation_write::service::RotationTime;
use crate::key_rotation_write::tests::fixtures::recorder::{
    Call, Recorder, archive_write_failure, injected,
};
use crate::key_rotation_write::writes::{
    archive_old_key, update_token as write_token, upsert_deprecated_key,
};
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::key_fields::policy::PolicyRequestBody;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;

// the one write a failure test breaks, so the rest of the effects stay real
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    Archive,
    Deprecated,
    Permission,
    UpdateColumn,
}

pub(crate) struct FixedArchiveClock {
    pub instant: DateTime<Utc>,
}

impl ArchiveClock for FixedArchiveClock {
    fn now(&self) -> DateTime<Utc> {
        self.instant
    }
}

// the write half of the operation against Postgres, with the non-write effects recorded in memory
pub(crate) struct DbEffects {
    pub recorder: Recorder,
    pub store: PostgresStore,
    pub clock: FixedArchiveClock,
    pub failure: Option<Failure>,
}

impl DbEffects {
    pub(crate) fn new(store: PostgresStore, now: DateTime<Utc>) -> Self {
        Self {
            recorder: Recorder::default(),
            store,
            clock: FixedArchiveClock { instant: now },
            failure: None,
        }
    }
}

#[async_trait]
impl RotationEffects for DbEffects {
    async fn organization(&self, organization_id: &str) -> Result<(), RotationError> {
        self.recorder.organization(organization_id).await
    }

    async fn output_token_estimates(
        &self,
        data: &RegenerateKeyRequest,
        existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError> {
        self.recorder
            .output_token_estimates(data, existing_metadata)
            .await
    }

    async fn batch_limits(
        &self,
        data: &RegenerateKeyRequest,
        existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError> {
        self.recorder.batch_limits(data, existing_metadata).await
    }

    async fn end_user_budget(
        &self,
        requested: Option<&str>,
        existing: Option<&str>,
    ) -> Result<(), RotationError> {
        self.recorder.end_user_budget(requested, existing).await
    }

    async fn update_hook(&self, request: &UpdateKeyRequest) -> Result<(), RotationError> {
        self.recorder.update_hook(request).await
    }

    async fn prepare(
        &self,
        request: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
        time: &RotationTime<'_>,
    ) -> Result<Row, RotationError> {
        self.recorder.prepare(request, existing, time).await
    }

    fn validate_alias(&self, alias: Option<&str>) -> Result<(), RotationError> {
        self.recorder.validate_alias(alias)
    }

    async fn unified_policy(
        &self,
        existing: &LiteLLMVerificationToken,
        patch: &Row,
        body: PolicyRequestBody,
    ) -> Result<(), RotationError> {
        self.recorder.unified_policy(existing, patch, body).await
    }

    async fn object_permission(
        &self,
        patch: &mut Row,
        existing_id: Option<&str>,
    ) -> Result<Option<String>, RotationError> {
        if self.failure == Some(Failure::Permission) {
            self.recorder.record(Call::Permission);
            return Err(injected("object_permission"));
        }
        self.recorder.object_permission(patch, existing_id).await
    }

    async fn jwt_mapping_keys(&self, old_hash: &str) -> Result<Vec<String>, RotationError> {
        self.recorder.jwt_mapping_keys(old_hash).await
    }

    async fn archive(
        &self,
        old: &LiteLLMVerificationToken,
        caller: &CallerIdentity,
        changed_by: Option<&str>,
    ) -> Result<(), RotationError> {
        self.recorder.archive(old, caller, changed_by).await?;
        if self.failure == Some(Failure::Archive) {
            return Err(archive_write_failure());
        }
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
        self.recorder
            .deprecated(old_hash, new_hash, revoke_at)
            .await?;
        if self.failure == Some(Failure::Deprecated) {
            return Err(injected("deprecated"));
        }
        upsert_deprecated_key(&self.store, old_hash, new_hash, revoke_at)
            .await
            .map_err(RotationError::from)
    }

    async fn update_token(
        &self,
        old_hash: &str,
        data: &BTreeMap<String, JsonData>,
    ) -> Result<Option<BTreeMap<String, JsonData>>, RotationError> {
        self.recorder.record(Call::UpdateToken(data.clone()));
        let mut written = data.clone();
        if self.failure == Some(Failure::UpdateColumn) {
            written.insert(
                String::from("not_a_column"),
                JsonData::String(String::from("boom")),
            );
        }
        let row = write_token(&self.store, old_hash, &written).await?;
        Ok(row)
    }

    async fn invalidate_permissions(&self, ids: [Option<String>; 2]) {
        self.recorder.invalidate_permissions(ids).await;
    }

    async fn delete_key_cache(&self, hashed_key: &str) {
        self.recorder.delete_key_cache(hashed_key).await;
    }

    async fn evict_mappings(&self, keys: &[String]) {
        self.recorder.evict_mappings(keys).await;
    }

    async fn sync_groups(
        &self,
        previous: &str,
        new: &str,
        update: Option<KeyAccessGroupUpdate<'_>>,
        existing: Option<&[String]>,
    ) -> Result<(), RotationError> {
        self.recorder
            .sync_groups(previous, new, update, existing)
            .await
    }

    fn queue_rotated(&self, event: RotatedEvent, caller: KeyEventCaller, changed_by: Option<&str>) {
        self.recorder.queue_rotated(event, caller, changed_by);
    }
}
