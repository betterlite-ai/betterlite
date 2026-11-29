use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::transport::InvalidationTransport as _;
use betterlite_auth::auth_key_lookup::jwt::get_jwt_key_mapping_cache_keys_for_tokens as jwt_cache_keys; // ast-grep-ignore: no-long-names
use betterlite_auth::auth_pubsub::endpoint::AuthPubSub;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_secrets::secret_codec::NonceSource;
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;
use chrono::{DateTime, Utc};

use crate::access_group_sync::key::{KeyAccessGroupUpdate, KeyRegeneration, sync_key_regeneration};
use crate::audit_events::identity::CallerIdentity;
use crate::key_events::types::{KeyEventCaller, RotatedEvent};
use crate::object_permissions::cache::invalidate_cached_object_permissions as invalidate_permissions_cache; // ast-grep-ignore: no-long-names

use super::super::effects::{RotationEffects, RotationEvents};
use super::super::error::RotationError;
use super::super::writes::{archive_old_key, update_token as write_token, upsert_deprecated_key};
use super::ServerRotationEffects;

#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl<N, D, E> RotationEffects for ServerRotationEffects<'_, N, D, E>
where
    N: NonceSource + Sync,
    D: SecretDiagnostics + Sync,
    E: AuthPubSub + 'static,
{
    async fn jwt_mapping_keys(&self, old_hash: &str) -> Result<Vec<String>, RotationError> {
        let keys = jwt_cache_keys(&[old_hash.to_owned()], self.jwt).await?;
        Ok(keys)
    }
    async fn archive(
        &self,
        old: &LiteLLMVerificationToken,
        caller: &CallerIdentity,
        changed_by: Option<&str>,
    ) -> Result<(), RotationError> {
        archive_old_key(self.store, old, caller, changed_by, self.archive_clock).await?;
        Ok(())
    }
    async fn deprecated(
        &self,
        old_hash: &str,
        new_hash: &str,
        revoke_at: DateTime<Utc>,
    ) -> Result<(), RotationError> {
        upsert_deprecated_key(self.store, old_hash, new_hash, revoke_at).await?;
        Ok(())
    }
    async fn update_token(
        &self,
        old_hash: &str,
        data: &BTreeMap<String, JsonData>,
    ) -> Result<Option<BTreeMap<String, JsonData>>, RotationError> {
        let row = write_token(self.store, old_hash, data).await?;
        Ok(row)
    }
    async fn invalidate_permissions(&self, ids: [Option<String>; 2]) {
        let [old_id, new_id] = ids;
        let object_permission_ids = [old_id.as_deref(), new_id.as_deref()];
        invalidate_permissions_cache(
            &object_permission_ids,
            self.invalidation,
            self.tasks,
            self.endpoint,
        )
        .await;
    }
    async fn delete_key_cache(&self, hashed_key: &str) {
        self.invalidation.delete_cache_key_object(hashed_key).await;
    }
    async fn evict_mappings(&self, keys: &[String]) {
        self.invalidation
            .transport
            .evict_and_broadcast(keys, self.invalidation)
            .await;
    }
    async fn sync_groups(
        &self,
        previous: &str,
        new: &str,
        update: Option<KeyAccessGroupUpdate<'_>>,
        existing: Option<&[String]>,
    ) -> Result<(), RotationError> {
        let regeneration = KeyRegeneration {
            previous_key_token: previous,
            new_key_token: new,
            update,
            existing_access_group_ids: existing,
        };
        sync_key_regeneration(self.groups, self.group_cache, regeneration).await?;
        Ok(())
    }
    fn queue_rotated(&self, event: RotatedEvent, caller: KeyEventCaller, changed_by: Option<&str>) {
        self.events.schedule_rotated(event, caller, changed_by);
    }
}
