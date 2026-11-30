use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use betterlite_auth::auth_limit_inputs::batch::{
    BatchEnqueuedTokenLimitField, BatchLimitRequest, enforce_batch_admin_only,
};
use betterlite_auth::auth_limit_inputs::error::ManagementEntity;
use betterlite_auth::auth_limit_inputs::estimates::{
    OutputTokenEstimateField, OutputTokenEstimateRequest, enforce_estimate_admin_only,
};
use betterlite_auth::auth_model_patterns::access_groups::AccessGroupLookup;
use betterlite_auth::auth_org_lookup::error::OrgLookupError;
use betterlite_auth::auth_org_lookup::organization::{OrgId, OrgLookup, get_org_object};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::resource_rows::organization::OrganizationTable;
use betterlite_db::team_rows::team::TeamFields;
use betterlite_mcp::access_group_servers::AccessGroupServerRows;
use betterlite_mcp::registry::servers::SharedRegistry;
use betterlite_mcp::server_record::MCPServer;
use betterlite_secrets::secret_codec::diagnostics::SecretDiagnostics;
use betterlite_secrets::secret_codec::{NonceSource, StoredCipher};

use crate::access_group_sync::cache::AccessGroupCache;
use crate::access_group_sync::key::KeyMembershipDatabase;
use crate::key_access::service_account::{TeamDirectory, validate_service_account_team};
use crate::key_fields::error::DecodeError;
use crate::key_fields::policy::{CustomKeyPolicyRequest, PolicyOperation, PolicyRequestBody};
use crate::key_fields::request::GenerateKeyRequest;
use crate::key_limit_policy::checks::{
    check_org_key_limits, validate_org_assignment as check_org_membership,
};
use crate::key_limit_policy::reads::KeyLimitReads;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_persistence::Row;
use crate::key_persistence::generation::generate_key_helper_fn;
use crate::key_persistence::input::GenerateKeyInput;
use crate::key_persistence::settings::KeyPersistenceState;
use crate::key_policy_fields::KeyClock;
use crate::key_policy_fields::generate::{GenerateError, effective_key_for_generate};
use crate::key_policy_fields::hooks::enforce_key_policy_hook;
use crate::key_policy_fields::unique_alias::enforce_unique_key_alias;
// ast-grep-ignore: no-long-names - B1219 owns this pinned LiteLLM function name.
use crate::key_reassignment::end_user_budget::validate_end_user_budget_id_change;
use crate::object_permissions::update::set_object_permission as persist_object_permission;
use crate::python_hooks::slots::LoadedHook;
use crate::resource_delegation::GrantReads;
use crate::resource_delegation::denial::Denial;
use crate::resource_delegation::gates::{GateError, validate_search_tools, validate_vector_stores};
use crate::resource_delegation::server_validation::{KeyServersError, validate_key_servers};

use super::caller::CreateCaller;
use super::effects::{KeyCreateEffects, SoftBudget};
use super::error::KeyCreateError;
use super::rows::create_soft_budget_row;

pub struct ServerKeyCreateEffects<'deps, 'state, N, D, Database: ?Sized, Cache: ?Sized, Rows> {
    pub prisma: Option<PrismaClient<'deps>>,
    pub caller: &'deps CreateCaller,
    pub auth: &'deps UserAPIKeyAuth,
    pub teams: Option<&'deps dyn TeamDirectory>,
    pub policy_hook: Option<&'deps LoadedHook>,
    pub cipher: &'deps StoredCipher<N, D>,
    pub clock: KeyClock<'deps>,
    pub persistence: &'deps KeyPersistenceState<'state, Database, Cache>,
    pub random: &'deps (dyn NonceSource + Sync),
    pub reads: &'deps dyn KeyLimitReads,
    pub orgs: &'deps OrgLookup,
    pub registry: &'deps SharedRegistry,
    pub rows: Option<&'deps Rows>,
    pub unified: Option<&'deps dyn AccessGroupLookup>,
}

#[cfg_attr(test, mutants::skip)]
#[async_trait]
impl<N, D, Database, Cache, Rows> KeyCreateEffects
    for ServerKeyCreateEffects<'_, '_, N, D, Database, Cache, Rows>
where
    N: NonceSource + Sync,
    D: SecretDiagnostics + Sync,
    Database: KeyMembershipDatabase + ?Sized,
    Cache: AccessGroupCache + ?Sized,
    Rows: AccessGroupServerRows,
{
    fn has_database(&self) -> bool {
        self.prisma.is_some()
    }

    async fn end_user_budget(&self, requested: Option<&str>) -> Result<(), KeyCreateError> {
        // ast-grep-ignore: no-long-names - B1219 owns this pinned LiteLLM function name.
        validate_end_user_budget_id_change(requested, None, &self.caller.team_caller(), self.prisma)
            .await
            .map_err(|error| KeyCreateError::Budget(Box::new(error)))
    }

    async fn output_token_estimates(
        &self,
        data: &GenerateKeyRequest,
    ) -> Result<(), KeyCreateError> {
        enforce_output_token_estimates(self.auth, data)
    }

    async fn batch_limits(&self, data: &GenerateKeyRequest) -> Result<(), KeyCreateError> {
        let mut sent = BTreeSet::new();
        if data.base.base.metadata.is_some() {
            sent.insert(BatchEnqueuedTokenLimitField::Metadata);
        }
        enforce_batch_admin_only(
            &BatchLimitRequest {
                metadata: upstream_metadata(data),
                model_fields_set: &sent,
            },
            None,
            self.auth,
            ManagementEntity::Key,
        )?;
        Ok(())
    }

    async fn service_account_team(&self) -> Result<(), KeyCreateError> {
        validate_service_account_team(None, self.teams)?;
        Ok(())
    }

    async fn custom_policy(&self, data: &GenerateKeyRequest) -> Result<(), KeyCreateError> {
        let clock = self.clock;
        let cipher = self.cipher;
        enforce_key_policy_hook(self.policy_hook, || {
            let effective =
                effective_key_for_generate(data, clock, cipher).map_err(policy_failure)?;
            Ok(CustomKeyPolicyRequest {
                operation: PolicyOperation::Generate,
                existing_key: None,
                effective_key: effective,
                request: PolicyRequestBody::Generate(data.clone()),
            })
        })
        .await
    }

    async fn create_soft_budget(
        &self,
        budget: SoftBudget<'_>,
    ) -> Result<Option<String>, KeyCreateError> {
        create_soft_budget_row(self.prisma, budget).await
    }

    async fn validate_resources(
        &self,
        mut permission: Option<&mut JsonData>,
        team: Option<&TeamFields>,
        is_proxy_admin: bool,
    ) -> Result<(), KeyCreateError> {
        let reads = GrantReads {
            client: self.prisma,
            registry: self.registry,
            rows: self.rows,
            unified: self.unified,
        };
        validate_key_servers(permission.as_deref_mut(), team, reads, is_proxy_admin, None)
            .await
            .map_err(servers_failure)?;
        if let Some(value) = permission.as_deref() {
            validate_search_tools(Some(value), team, is_proxy_admin).map_err(gate_failure)?;
            validate_vector_stores(Some(value), team, is_proxy_admin).map_err(gate_failure)?;
        }
        Ok(())
    }

    async fn set_object_permission(
        &self,
        fields: &mut BTreeMap<String, JsonData>,
    ) -> Result<(), KeyCreateError> {
        let servers: Vec<MCPServer> = {
            let registry = self.registry.read().await;
            registry.get_registry().into_iter().cloned().collect()
        };
        let refs: Vec<&MCPServer> = servers.iter().collect();
        persist_object_permission(fields, self.prisma, &refs).await?;
        Ok(())
    }

    async fn unique_alias(&self, alias: Option<&str>) -> Result<(), KeyCreateError> {
        enforce_unique_key_alias(alias, self.prisma.map(|client| client.writer), None).await?;
        Ok(())
    }

    async fn validate_org_assignment(
        &self,
        caller_user_id: Option<&str>,
        organization_id: &str,
    ) -> Result<(), KeyCreateError> {
        check_org_membership(caller_user_id, organization_id, self.reads).await?;
        Ok(())
    }

    async fn load_organization(
        &self,
        organization_id: &str,
    ) -> Result<Option<OrganizationTable>, KeyCreateError> {
        match get_org_object(self.orgs, OrgId::Text(organization_id.to_owned()), true).await {
            Ok(organization) => Ok(organization),
            Err(OrgLookupError::NotFound { .. }) => Ok(None),
            Err(error) => Err(KeyCreateError::Internal {
                message: error.to_string(),
            }),
        }
    }

    async fn org_limits(
        &self,
        organization: &OrganizationTable,
        request: &KeyLimitRequest,
    ) -> Result<(), KeyCreateError> {
        check_org_key_limits(organization, request, self.reads).await?;
        Ok(())
    }

    async fn persist(&self, input: &GenerateKeyInput) -> Result<Row, KeyCreateError> {
        generate_key_helper_fn(self.persistence, input, self.cipher, self.random)
            .await
            .map_err(KeyCreateError::from)
    }
}

pub(super) fn enforce_output_token_estimates(
    auth: &UserAPIKeyAuth,
    data: &GenerateKeyRequest,
) -> Result<(), KeyCreateError> {
    let fields = estimate_fields(data);
    let key = &data.base.key_fields;
    enforce_estimate_admin_only(
        &OutputTokenEstimateRequest {
            metadata: upstream_metadata(data),
            estimate: key.estimated_output_tokens.clone().flatten(),
            estimate_per_model: key
                .per_model_output_tokens
                .as_ref()
                .and_then(Option::as_ref),
            model_fields_set: &fields,
        },
        None,
        auth,
        ManagementEntity::Key,
    )
    .map_err(KeyCreateError::from)
}

fn upstream_metadata(data: &GenerateKeyRequest) -> Option<&BTreeMap<String, JsonData>> {
    data.base
        .base
        .metadata
        .as_ref()
        .and_then(Option::as_ref)
        .map(|payload| &payload.0)
}

fn estimate_fields(data: &GenerateKeyRequest) -> BTreeSet<OutputTokenEstimateField> {
    let key = &data.base.key_fields;
    let mut sent = BTreeSet::new();
    if data.base.base.metadata.is_some() {
        sent.insert(OutputTokenEstimateField::Metadata);
    }
    if key.estimated_output_tokens.is_some() {
        sent.insert(OutputTokenEstimateField::Estimate);
    }
    if key.per_model_output_tokens.is_some() {
        sent.insert(OutputTokenEstimateField::EstimatePerModel);
    }
    sent
}

// a generate policy request is built only after the hook proved to be a coroutine, so this runs inside the closure
fn policy_failure(error: GenerateError) -> DecodeError {
    match error {
        GenerateError::Decode(error) => error,
        other => DecodeError::Document(serde_json::Error::io(std::io::Error::other(
            other.to_string(),
        ))),
    }
}

fn servers_failure<RowError>(error: KeyServersError<RowError>) -> KeyCreateError
where
    RowError: std::error::Error + Send + Sync + 'static,
{
    match error {
        KeyServersError::Denied(denial) => KeyCreateError::http(Denial::STATUS_CODE, denial.detail),
        other => KeyCreateError::Internal {
            message: other.to_string(),
        },
    }
}

fn gate_failure(error: GateError) -> KeyCreateError {
    match error {
        GateError::Denied(denial) => KeyCreateError::http(Denial::STATUS_CODE, denial.detail),
        GateError::Requested(error) => KeyCreateError::Internal {
            message: error.to_string(),
        },
    }
}
