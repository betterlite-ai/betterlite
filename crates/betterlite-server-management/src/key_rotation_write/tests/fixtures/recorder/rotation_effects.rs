use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use chrono::{DateTime, Utc};
use secrecy::ExposeSecret as _;

use crate::access_group_sync::key::KeyAccessGroupUpdate;
use crate::key_events::types::{KeyEventCaller, RotatedEvent};
use crate::key_patch_fields::Row;
use crate::key_rotation_write::effects::RotationEffects;
use crate::key_rotation_write::error::RotationError;
use crate::key_rotation_write::service::RotationTime;
use betterlite_server_base::audit_events::identity::CallerIdentity;
use betterlite_server_base::key_fields::policy::PolicyRequestBody;
use betterlite_server_base::key_fields::regenerate::RegenerateKeyRequest;
use betterlite_server_base::key_fields::update::UpdateKeyRequest;

use super::{
    Call, DeprecatedCall, EndUserBudgetCall, GroupUpdate, PolicyCall, QueueCall, Recorder,
    SyncCall, TokenUpdate, archive_write_failure,
};

#[async_trait]
impl RotationEffects for Recorder {
    async fn organization(&self, organization_id: &str) -> Result<(), RotationError> {
        self.record(Call::Organization(organization_id.to_owned()));
        self.failure("organization")
    }

    async fn output_token_estimates(
        &self,
        _data: &RegenerateKeyRequest,
        _existing_metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError> {
        self.record(Call::Estimates);
        self.failure("output_token_estimates")
    }

    async fn batch_limits(
        &self,
        data: &RegenerateKeyRequest,
        _metadata: &BTreeMap<String, JsonData>,
    ) -> Result<(), RotationError> {
        let has_metadata = data.base.base.metadata.is_some();
        let call = Call::Batch(has_metadata);
        self.record(call);
        self.failure("batch_limits")
    }

    async fn end_user_budget(
        &self,
        requested: Option<&str>,
        existing: Option<&str>,
    ) -> Result<(), RotationError> {
        let budget = EndUserBudgetCall {
            requested: requested.map(str::to_owned),
            existing: existing.map(str::to_owned),
        };
        self.record(Call::EndUserBudget(budget));
        self.failure("end_user_budget")
    }

    async fn update_hook(&self, request: &UpdateKeyRequest) -> Result<(), RotationError> {
        let supplied = request.project()?.supplied;
        self.record(Call::Hook(supplied));
        self.failure("update_hook")
    }

    async fn prepare(
        &self,
        request: &UpdateKeyRequest,
        _existing: &LiteLLMVerificationToken,
        _time: &RotationTime<'_>,
    ) -> Result<Row, RotationError> {
        let supplied = request.project()?.supplied;
        self.record(Call::Prepare {
            request: supplied,
            patch: self.patch.clone(),
        });
        self.failure("prepare")?;
        Ok(self.patch.clone())
    }

    fn validate_alias(&self, alias: Option<&str>) -> Result<(), RotationError> {
        self.record(Call::Alias(alias.map(str::to_owned)));
        self.failure("validate_alias")
    }

    async fn unified_policy(
        &self,
        _existing: &LiteLLMVerificationToken,
        _patch: &Row,
        body: PolicyRequestBody,
    ) -> Result<(), RotationError> {
        let (regenerate, empty_body) = match &body {
            PolicyRequestBody::Regenerate(request) => {
                (true, request.project()?.supplied.is_empty())
            }
            PolicyRequestBody::Generate(_) | PolicyRequestBody::Update(_) => (false, false),
        };
        self.record(Call::Policy(PolicyCall {
            regenerate,
            empty_body,
        }));
        self.failure("unified_policy")
    }

    async fn object_permission(
        &self,
        _patch: &mut Row,
        _existing_id: Option<&str>,
    ) -> Result<Option<String>, RotationError> {
        self.record(Call::Permission);
        self.failure("object_permission")?;
        Ok(self.permission.clone())
    }

    async fn jwt_mapping_keys(&self, old_hash: &str) -> Result<Vec<String>, RotationError> {
        self.record(Call::Jwt(old_hash.to_owned()));
        self.failure("jwt_mapping_keys")?;
        Ok(self.jwt_keys.clone())
    }

    async fn archive(
        &self,
        old: &LiteLLMVerificationToken,
        _caller: &CallerIdentity,
        _changed_by: Option<&str>,
    ) -> Result<(), RotationError> {
        let token = old
            .token
            .as_ref()
            .map_or_else(String::new, |token| token.expose_secret().to_owned());
        self.record(Call::Archive(token));
        if self.fail_at == Some("archive") {
            return Err(archive_write_failure());
        }
        Ok(())
    }

    async fn deprecated(
        &self,
        old_hash: &str,
        new_hash: &str,
        revoke_at: DateTime<Utc>,
    ) -> Result<(), RotationError> {
        self.record(Call::Deprecated(DeprecatedCall {
            old_hash: old_hash.to_owned(),
            new_hash: new_hash.to_owned(),
            revoke_at,
        }));
        self.failure("deprecated")
    }

    async fn update_token(
        &self,
        _old_hash: &str,
        data: &BTreeMap<String, JsonData>,
    ) -> Result<Option<BTreeMap<String, JsonData>>, RotationError> {
        self.record(Call::UpdateToken(data.clone()));
        self.failure("update_token")?;
        match &self.update {
            TokenUpdate::Echo => Ok(Some(Self::echo(data))),
            TokenUpdate::Missing => Ok(None),
            TokenUpdate::Fixed(row) => Ok(Some(row.clone())),
        }
    }

    async fn invalidate_permissions(&self, ids: [Option<String>; 2]) {
        self.record(Call::Invalidate(ids));
    }

    async fn delete_key_cache(&self, hashed_key: &str) {
        self.record(Call::DeleteKeyCache(hashed_key.to_owned()));
    }

    async fn evict_mappings(&self, keys: &[String]) {
        self.record(Call::Evict(keys.to_vec()));
    }

    async fn sync_groups(
        &self,
        previous: &str,
        new: &str,
        update: Option<KeyAccessGroupUpdate<'_>>,
        existing: Option<&[String]>,
    ) -> Result<(), RotationError> {
        let stored = existing.map(<[String]>::to_vec);
        let call = SyncCall {
            previous: previous.to_owned(),
            new: new.to_owned(),
            update: GroupUpdate::of(update),
            existing: stored,
        };
        self.record(Call::Sync(call));
        self.failure("sync_groups")
    }

    fn queue_rotated(
        &self,
        event: RotatedEvent,
        _caller: KeyEventCaller,
        changed_by: Option<&str>,
    ) {
        let key = event
            .response
            .response
            .key
            .as_ref()
            .and_then(Option::as_ref)
            .map_or_else(String::new, |token| token.expose_secret().to_owned());
        self.record(Call::Queue(QueueCall {
            changed_by: changed_by.map(str::to_owned),
            has_data: event.data.is_some(),
            key,
        }));
        self.store_rotated(event);
    }
}
