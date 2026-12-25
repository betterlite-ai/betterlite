use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use betterlite_auth::auth_key_lookup::jwt::get_jwt_key_mapping_cache_keys_for_tokens as jwt_cache_keys; // ast-grep-ignore: no-long-names
use betterlite_auth::auth_limit_inputs::batch::enforce_batch_admin_only;
use betterlite_auth::auth_limit_inputs::batch::{BatchEnqueuedTokenLimitField, BatchLimitRequest};
use betterlite_auth::auth_limit_inputs::error::ManagementEntity;
use betterlite_auth::auth_limit_inputs::estimates::{
    OutputTokenEstimateRequest, enforce_estimate_admin_only,
};
use betterlite_auth::auth_pubsub::endpoint::AuthPubSub;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_secrets::secret_codec::NonceSource;
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;
use chrono::{DateTime, Utc};

use crate::access_group_sync::cache::AccessGroupCache;
use crate::access_group_sync::key::{
    KeyAccessGroupUpdate, KeyMembershipDatabase, KeyRegeneration, sync_key_regeneration,
};
use crate::key_events::types::{KeyEventCaller, RotatedEvent};
use crate::key_limit_policy::checks::validate_org_assignment;
use crate::key_patch_fields::Row;
use crate::key_patch_fields::prepare::{PrepareContext, prepare_key_update_data};
use crate::key_policy_fields::KeyClock;
use crate::key_policy_fields::alias::validate_key_alias_format;
use crate::key_policy_fields::columns::update_policy_request;
use crate::key_policy_fields::hooks::{enforce_key_policy_hook, enforce_key_update_hook};
use crate::key_reassignment::end_user_budget::validate_end_user_budget_id_change as validate_budget_id_change; // ast-grep-ignore: no-long-names
use crate::object_permissions::cache::invalidate_cached_object_permissions as invalidate_permissions_cache; // ast-grep-ignore: no-long-names
use crate::object_permissions::update::handle_update_object_permission_common as update_object_permission; // ast-grep-ignore: no-long-names
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::key_fields::policy::{PolicyOperation, PolicyRequestBody};
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;
use betterlite_server_base::team_access::caller::TeamCaller;

use super::super::effects::RotationEffects;
use super::super::error::RotationError;
use super::super::service::RotationTime;
use super::super::writes::{archive_old_key, update_token as write_token, upsert_deprecated_key};
use super::{ServerRotationEffects, estimate_fields, metadata_of};

// the route that builds this wiring arrives with B895's authorization work; no test here builds it
#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl<N, D, E, G, C> RotationEffects for ServerRotationEffects<'_, N, D, E, G, C>
where
    N: NonceSource + Sync,
    D: SecretDiagnostics + Sync,
    E: AuthPubSub + 'static,
    G: KeyMembershipDatabase,
    C: AccessGroupCache,
{
    async fn organization(&self, organization_id: &str) -> Result<(), RotationError> {
        let caller = TeamCaller::try_from(self.auth)?;
        validate_org_assignment(caller.user_id.as_deref(), organization_id, self.reads).await?;
        Ok(())
    }
    async fn output_token_estimates(
        &self,
        data: &RegenerateKeyRequest,
        existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError> {
        let key = &data.base.key_fields;
        enforce_estimate_admin_only(
            &OutputTokenEstimateRequest {
                metadata: metadata_of(data),
                estimate: key.estimated_output_tokens.flatten(),
                estimate_per_model: key
                    .per_model_output_tokens
                    .as_ref()
                    .and_then(Option::as_ref),
                model_fields_set: &estimate_fields(data),
            },
            Some(existing_metadata),
            self.auth,
            ManagementEntity::Key,
        )?;
        Ok(())
    }
    async fn batch_limits(
        &self,
        data: &RegenerateKeyRequest,
        existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError> {
        let mut fields = BTreeSet::new();
        if data.base.base.metadata.is_some() {
            fields.insert(BatchEnqueuedTokenLimitField::Metadata);
        }
        let request = BatchLimitRequest {
            metadata: metadata_of(data),
            model_fields_set: &fields,
        };
        enforce_batch_admin_only(
            &request,
            Some(existing_metadata),
            self.auth,
            ManagementEntity::Key,
        )?;
        Ok(())
    }
    async fn end_user_budget(
        &self,
        requested: Option<&str>,
        existing: Option<&str>,
    ) -> Result<(), RotationError> {
        let caller = TeamCaller::try_from(self.auth)?;
        validate_budget_id_change(requested, existing, &caller, self.prisma)
            .await
            .map_err(|error| RotationError::Budget(Box::new(error)))?;
        Ok(())
    }
    async fn update_hook(&self, request: &UpdateKeyRequest) -> Result<(), RotationError> {
        enforce_key_update_hook(self.hooks.update.as_ref(), request).await?;
        Ok(())
    }
    async fn prepare(
        &self,
        request: &UpdateKeyRequest,
        existing: &LiteLLMVerificationToken,
        time: &RotationTime<'_>,
    ) -> Result<Row, RotationError> {
        let mut warnings = Vec::new();
        let mut context = PrepareContext {
            existing,
            clock: KeyClock {
                now: time.now,
                reset: time.reset,
                database: time.database,
            },
            flags: self.flags,
            models: self.models,
            configured: self.configured,
            warnings: &mut warnings,
        };
        let patch = prepare_key_update_data(request, self.cipher, &mut context).await?;
        Ok(patch)
    }
    fn validate_alias(&self, alias: Option<&str>) -> Result<(), RotationError> {
        validate_key_alias_format(alias, self.alias_rule)?;
        Ok(())
    }
    async fn unified_policy(
        &self,
        existing: &LiteLLMVerificationToken,
        patch: &Row,
        body: PolicyRequestBody,
    ) -> Result<(), RotationError> {
        let Some(hook) = self.hooks.policy.as_ref() else {
            return Ok(());
        };
        let request = update_policy_request(PolicyOperation::Regenerate, existing, patch, body)?;
        enforce_key_policy_hook(Some(hook), || Ok(request)).await?;
        Ok(())
    }
    async fn object_permission(
        &self,
        patch: &mut Row,
        existing_id: Option<&str>,
    ) -> Result<Option<String>, RotationError> {
        if !patch.contains_key("object_permission") {
            return Ok(None);
        }
        let permission_id =
            update_object_permission(patch, existing_id, self.prisma, self.registry).await?;
        Ok(permission_id)
    }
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
