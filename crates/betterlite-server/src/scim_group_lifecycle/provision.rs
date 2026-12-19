mod tests;
use super::Engine;
use crate::key_persistence::{
    error::KeyPersistenceError,
    generation::generate_key_helper_fn,
    input::{ArgsMap, GenerateKeyInput, RequestType, TableName},
    settings::{KeyPersistenceSettings, KeyPersistenceState},
};
use crate::routes::team_create::engine::fresh_cipher;
use crate::state::audit_sink::Slot;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::key_user_writes::{
    WritePorts,
    retry::{FailureEvent, FailureFuture, FailureSink, SystemWriteClock},
};
use betterlite_db::migration_ledger::lock::{LockError, SystemJitter};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_spend::TokioPause;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_server_base::key_fields::{
    decode::decode_group, error::DecodeError, values::Amount,
};
use betterlite_server_management::access_group_sync::key::postgres::PostgresKeyMembership;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_policy_fields::KeyClock;
use betterlite_server_management::object_permissions::{
    error::ObjectPermissionError, update::set_object_permission,
};
use betterlite_server_management::organization_members::{
    service::{
        AddContext, MemberAccess, MemberAccessError, MemberCaller, MemberDefaults, add::add_members,
    },
    store::postgres::PostgresMemberStore,
};
use betterlite_server_management::proxy_request_contracts::user::NewUserRequest;
use betterlite_server_management::scim_member_provision::{ProvisionError, Provisioner};
use betterlite_server_management::scim_projections::lookups::ScimLookups;
use betterlite_server_management::scim_records::group::Group;
use betterlite_server_management::user_delete::audit::{
    SinkUserAudit, UserAudit as _, UserAuditSubject,
};
use betterlite_server_management::user_fields::membership::{
    OrganizationAddCall, OrganizationAddError, OrganizationMemberAdder,
};
use betterlite_server_management::user_management::{
    CreateEffects, CreateSettings, fields::Fields,
};
use chrono::Utc;
use serde::Deserialize;
use std::future::ready;
use std::sync::Arc;
use thiserror::Error;

struct Effects<'a> {
    engine: &'a Engine,
    store: &'a PostgresStore,
}

impl Engine {
    pub(super) async fn admit(
        &self,
        store: &PostgresStore,
        group: &Group,
    ) -> Result<Vec<String>, ProvisionError> {
        let settings = &self.server.config.sections;
        let now = Utc::now();
        let effects = Effects {
            engine: self,
            store,
        };
        let provisioner = Provisioner {
            store,
            scim: &settings.scim_role_settings.roles,
            effects: &effects,
            org_adder: &effects,
            team_adder: self.add.as_ref(),
            settings: CreateSettings {
                fields: &settings.user_fields,
                defaults: self.create.member_params.as_ref(),
                teams: &settings.default_user_teams,
                reset: &settings.budget_reset,
                clocks: ResetClocks {
                    reset_now: now,
                    calendar_now: now,
                    calendar_timezone: None,
                },
                zones: &self.create.database,
            },
        };
        let result = Box::pin(provisioner.extract_group_member_ids(group)).await?;
        Ok(result.all_member_ids)
    }
}

#[derive(Debug, Error)]
enum UserError {
    #[error(transparent)]
    Decode(#[from] DecodeError),
    #[error(transparent)]
    Write(#[from] KeyPersistenceError),
    #[error(transparent)]
    Random(#[from] LockError),
    #[error(transparent)]
    Permission(#[from] ObjectPermissionError),
    #[error("User cache unavailable")]
    Cache,
}

#[derive(Deserialize)]
struct Placeholder {
    user_id: String,
    user_email: String,
    user_alias: Option<String>,
    user_role: Option<String>,
    metadata: Option<Fields>,
    models: Option<Vec<String>>,
    max_budget: Option<Amount>,
    budget_duration: Option<String>,
    team_id: Option<String>,
    object_permission_id: Option<String>,
    tpm_limit: Option<i64>,
    rpm_limit: Option<i64>,
    max_parallel_requests: Option<i64>,
    model_max_budget: Option<Fields>,
}

impl From<Placeholder> for GenerateKeyInput {
    fn from(user: Placeholder) -> Self {
        let defaults = Self::default();
        Self {
            request_type: RequestType::User,
            table_name: Some(TableName::User),
            user_id: Some(user.user_id),
            user_email: Some(user.user_email),
            user_alias: user.user_alias,
            user_role: user.user_role,
            metadata: ArgsMap(user.metadata),
            models: user.models.unwrap_or_default(),
            max_budget: user.max_budget.map(|amount| amount.0),
            budget_duration: user.budget_duration,
            team_id: user.team_id,
            object_permission_id: user.object_permission_id,
            tpm_limit: user.tpm_limit,
            rpm_limit: user.rpm_limit,
            max_parallel_requests: user.max_parallel_requests,
            model_max_budget: ArgsMap(user.model_max_budget),
            ..defaults
        }
    }
}

#[async_trait]
impl CreateEffects for Effects<'_> {
    type Error = UserError;
    async fn object_permission(&self, fields: &mut Fields) -> Result<(), Self::Error> {
        let client = PrismaClient {
            writer: self.store,
            reader: self.store,
            availability: &self.engine.create.availability,
        };
        set_object_permission(fields, Some(client), &[]).await?;
        Ok(())
    }

    async fn generate_user(&self, fields: &Fields) -> Result<Fields, Self::Error> {
        let input = GenerateKeyInput::from(decode_group::<Placeholder>(fields)?);
        let create = &self.engine.create;
        let membership = PostgresKeyMembership {
            client: Some(PrismaClient {
                writer: self.store,
                reader: self.store,
                availability: &create.availability,
            }),
        };
        let persistence = KeyPersistenceState {
            database: Some(self.store),
            models: None,
            configured: None,
            membership: &membership,
            cache: create.invalidation.as_deref().ok_or(UserError::Cache)?,
            settings: &KeyPersistenceSettings::from_config(&self.engine.server.config),
            ports: WritePorts {
                clock: &SystemWriteClock,
                jitter: &SystemJitter::try_new()?,
                pause: &TokioPause,
                sink: self,
            },
            clock: KeyClock {
                now: Utc::now(),
                reset: &create.budget_reset,
                database: &create.database,
            },
        };
        let cipher = fresh_cipher(&create.cipher_settings);
        Ok(Box::pin(generate_key_helper_fn(
            &persistence,
            &input,
            &cipher,
            &OsNonces,
        ))
        .await?)
    }

    fn schedule_hook(&self, _request: &NewUserRequest, response: &Fields, auth: &UserAPIKeyAuth) {
        let Some(JsonData::String(id)) = response.get("user_id") else {
            return;
        };
        let Ok(caller) = CreateCaller::from_auth(auth) else {
            return;
        };
        let parts = Slot::parts(&self.engine.server);
        let audit = SinkUserAudit {
            sink: Arc::clone(&parts.sink),
            spawner: Arc::clone(&parts.spawner),
            litellm_proxy_admin_name: Some(self.engine.create.proxy_admin_name.to_owned()),
        };
        let store = self.store.clone();
        let user_id = id.clone();
        let _task = self.engine.server.auth_key_lookup.tasks.spawn(async move {
            let directory = ScimLookups { store: &store };
            if let Ok(user) = directory.check_user_exists(&user_id).await {
                let subject = UserAuditSubject {
                    user: &user,
                    caller: &caller.identity(),
                    changed_by: caller.user_id.as_deref(),
                };
                if let Err(error) = audit.schedule_created(&subject) {
                    tracing::warn!(%error,"SCIM user audit failed");
                }
            }
        });
    }
}

impl FailureSink for Effects<'_> {
    fn record(&self, event: FailureEvent<'_>) -> FailureFuture<'_> {
        tracing::error!(error=%event.error,"SCIM user persistence failed");
        Box::pin(ready(()))
    }
}

#[async_trait]
impl OrganizationMemberAdder for Effects<'_> {
    async fn add_member(&self, call: OrganizationAddCall<'_>) -> Result<(), OrganizationAddError> {
        let identity =
            CreateCaller::from_auth(call.caller).map_err(|error| OrganizationAddError {
                message: error.to_string(),
            })?;
        let caller = MemberCaller {
            admin_view: identity.is_proxy_admin(),
            user_id: identity.user_id,
            user_role: identity.user_role.map(|role| role.to_string()),
        };
        let create = &self.engine.create;
        let context = AddContext {
            store: Some(&PostgresMemberStore::new(self.store)),
            access: self,
            caller: &caller,
            defaults: &MemberDefaults {
                settings: create.member_settings.clone(),
                params: create.member_params.clone(),
            },
        };
        add_members(&context, call.request)
            .await
            .map(drop)
            .map_err(|error| OrganizationAddError {
                message: error.to_string(),
            })
    }
}

#[async_trait]
impl MemberAccess for Effects<'_> {
    async fn verify(
        &self,
        _organization_id: &str,
        caller: &MemberCaller,
    ) -> Result<(), MemberAccessError> {
        if caller.admin_view {
            Ok(())
        } else {
            Err(MemberAccessError::Denied)
        }
    }
}
