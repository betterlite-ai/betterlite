use async_trait::async_trait;
use betterlite_auth::auth_pubsub::endpoint::AuthPubSub;
use betterlite_db::identity_rows::key::LiteLLMVerificationToken;
use betterlite_secrets::secret_codec::NonceSource;
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;

use crate::key_fields::policy::PolicyRequestBody;
use crate::key_fields::update::UpdateKeyRequest;
use crate::key_patch_fields::Row;
use crate::key_patch_fields::prepare::{PrepareContext, prepare_key_update_data};
use crate::key_policy_fields::KeyClock;
use crate::key_policy_fields::PolicyOperation;
use crate::key_policy_fields::alias::validate_key_alias_format;
use crate::key_policy_fields::columns::update_policy_request;
use crate::key_policy_fields::hooks::{enforce_key_policy_hook, enforce_key_update_hook};
use crate::object_permissions::update::handle_update_object_permission_common as update_object_permission; // ast-grep-ignore: no-long-names

use super::super::effects::RotationEffects;
use super::super::error::RotationError;
use super::super::service::RotationTime;
use super::ServerRotationEffects;

#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl<N, D, E> RotationEffects for ServerRotationEffects<'_, N, D, E>
where
    N: NonceSource + Sync,
    D: SecretDiagnostics + Sync,
    E: AuthPubSub + 'static,
{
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
}
