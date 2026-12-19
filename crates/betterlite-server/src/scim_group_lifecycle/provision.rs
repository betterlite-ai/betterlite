mod input;
mod tests;
use self::input::Placeholder;
use super::Engine;
use crate::alerting::runtime::AlertRuntime;
use crate::key_persistence::{
    error::KeyPersistenceError,
    generation::generate_key_helper_fn,
    input::GenerateKeyInput,
    settings::{KeyPersistenceSettings, KeyPersistenceState},
};
use crate::routes::team_create::engine::fresh_cipher;
use crate::state::audit_sink::Slot;
use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::key_user_writes::{
    WritePorts,
    retry::{FailureEvent, FailureFuture, FailureSink, SystemWriteClock},
};
use betterlite_db::migration_ledger::lock::{LockError, SystemJitter};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_db::tool_spend::TokioPause;
use betterlite_logging::budget_email::event::WebhookEvent;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_server_base::key_fields::{decode::decode_group, error::DecodeError};
use betterlite_server_management::access_group_sync::key::postgres::PostgresKeyMembership;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::key_event_sinks::ports::KeyCreatedMailer;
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
use betterlite_server_management::scim_records::group::Group;
use betterlite_server_management::user_delete::{
    audit::SinkUserAudit,
    hook::{CreatedUser, UserCreatedHook},
    postgres::PostgresCreatedUserDirectory,
};
use betterlite_server_management::user_fields::membership::{
    OrganizationAddCall, OrganizationAddError, OrganizationMemberAdder,
};
use betterlite_server_management::user_management::{
    CreateEffects, CreateSettings, fields::Fields,
};
use chrono::Utc;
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

    fn schedule_hook(&self, request: &NewUserRequest, response: &Fields, auth: &UserAPIKeyAuth) {
        let server = Arc::clone(&self.engine.server);
        let parts = Slot::parts_with_tracker(&server, &server.auth_key_lookup.tasks);
        let store = self.store.clone();
        let send_invite = request.send_invite_email;
        let caller = auth.clone();
        let result = decode_group::<NewUserRequest>(response);
        let audit = SinkUserAudit {
            sink: Arc::clone(&parts.sink),
            spawner: Arc::clone(&parts.spawner),
            litellm_proxy_admin_name: Some(self.engine.create.proxy_admin_name.to_owned()),
        };
        let _task = self.engine.server.auth_key_lookup.tasks.spawn(async move {
            let user = match result {
                Ok(user) => user,
                Err(error) => {
                    tracing::error!(%error, "SCIM creation hook response failed");
                    return;
                }
            };
            let created = CreatedUser {
                token: None,
                spend: user.base.spend.flatten().map(|amount| amount.0),
                max_budget: user.max_budget.map(|amount| amount.0),
                user_id: user.base.user_id.flatten(),
                user_email: user.user_email,
                team_id: user.base.team_id.flatten(),
                key_alias: user.base.key_alias.flatten(),
            };
            let hook = UserCreatedHook {
                alerting: &server.config.sections.user_delete.alerting,
                mailer: Arc::new(Invitations(server.shared.proxy_logging.slack_alerting())),
                directory: Some(&PostgresCreatedUserDirectory { store: &store }),
                audit: &audit,
                tasks: &server.auth_key_lookup.tasks,
            };
            if let Err(error) = hook.run(send_invite, &created, &caller).await {
                tracing::error!(%error, "SCIM user creation hook failed");
            }
        });
    }
}

struct Invitations(Arc<AlertRuntime>);

#[async_trait]
impl KeyCreatedMailer for Invitations {
    async fn send(&self, event: WebhookEvent) {
        if let Err(error) = self.0.send_key_invitation_email(&event).await {
            tracing::warn!(%error, "SCIM invitation delivery failed");
        }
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
