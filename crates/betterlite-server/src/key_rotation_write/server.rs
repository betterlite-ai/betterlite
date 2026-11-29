mod persistence;
mod policy;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::AuthInvalidation;
use betterlite_auth::auth_key_lookup::jwt::JwtMappingSource;
use betterlite_auth::auth_limit_inputs::batch::enforce_batch_admin_only;
use betterlite_auth::auth_limit_inputs::batch::{BatchEnqueuedTokenLimitField, BatchLimitRequest};
use betterlite_auth::auth_limit_inputs::error::ManagementEntity;
use betterlite_auth::auth_limit_inputs::estimates::{
    OutputTokenEstimateField, OutputTokenEstimateRequest, enforce_estimate_admin_only,
};
use betterlite_auth::auth_pubsub::endpoint::AuthPubSub;
use betterlite_auth::auth_pubsub::publish::PublishTasks;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::key_policy_fields::AliasRule;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::resource_repository::model::ModelRepository;
use betterlite_logging::callback_config::FeatureFlags;
use betterlite_mcp::server_record::MCPServer;
use betterlite_router::catalog_updates::catalog::DeploymentCatalog;
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;
use betterlite_secrets::secret_codec::{NonceSource, StoredCipher};

use crate::access_group_sync::cache::AccessGroupCache;
use crate::access_group_sync::key::KeyMembershipDatabase;
use crate::key_archive::clock::ArchiveClock;
use crate::key_fields::regenerate::RegenerateKeyRequest;
use crate::key_limit_policy::checks::validate_org_assignment;
use crate::key_limit_policy::reads::KeyLimitReads;
use crate::key_policy_fields::hooks::KeyHooks;
use crate::key_reassignment::end_user_budget::validate_end_user_budget_id_change as validate_budget_id_change; // ast-grep-ignore: no-long-names
use crate::team_access::caller::TeamCaller;

use super::effects::{RotationEffects, RotationEvents};
use super::error::RotationError;

// the production wiring of every key_rotation_write effect, one borrowed field per typed dependency
pub struct ServerRotationEffects<'deps, N, D, E> {
    pub auth: &'deps UserAPIKeyAuth,
    pub reads: &'deps dyn KeyLimitReads,
    pub prisma: Option<PrismaClient<'deps>>,
    pub hooks: &'deps KeyHooks,
    pub cipher: &'deps StoredCipher<N, D>,
    pub flags: FeatureFlags,
    pub models: Option<&'deps ModelRepository<'deps>>,
    pub configured: Option<&'deps DeploymentCatalog>,
    pub registry: &'deps [&'deps MCPServer],
    pub alias_rule: Option<&'deps AliasRule<'deps>>,
    pub jwt: &'deps dyn JwtMappingSource,
    pub store: &'deps PostgresStore,
    pub archive_clock: &'deps dyn ArchiveClock,
    pub invalidation: &'deps AuthInvalidation,
    pub tasks: &'deps PublishTasks,
    pub endpoint: Option<&'deps Arc<E>>,
    pub groups: &'deps dyn KeyMembershipDatabase,
    pub group_cache: &'deps dyn AccessGroupCache,
    pub events: &'deps dyn RotationEvents,
}

// litellm sends the request model's own field set, so presence, not the flattened value, decides
#[cfg_attr(test, mutants::skip)]
fn estimate_fields(data: &RegenerateKeyRequest) -> BTreeSet<OutputTokenEstimateField> {
    let base = &data.base.base;
    let key = &data.base.key_fields;
    let mut fields = BTreeSet::new();
    if base.metadata.is_some() {
        fields.insert(OutputTokenEstimateField::Metadata);
    }
    if key.estimated_output_tokens.is_some() {
        fields.insert(OutputTokenEstimateField::Estimate);
    }
    if key.per_model_output_tokens.is_some() {
        fields.insert(OutputTokenEstimateField::EstimatePerModel);
    }
    fields
}
#[cfg_attr(test, mutants::skip)]
fn metadata_of(data: &RegenerateKeyRequest) -> Option<&BTreeMap<String, JsonData>> {
    data.base
        .base
        .metadata
        .as_ref()
        .and_then(Option::as_ref)
        .map(|payload| &payload.0)
}

// the route that builds this wiring arrives with B895's authorization work; no test here builds it
#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl<N, D, E> RotationEffects for ServerRotationEffects<'_, N, D, E>
where
    N: NonceSource + Sync,
    D: SecretDiagnostics + Sync,
    E: AuthPubSub + 'static,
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
}
