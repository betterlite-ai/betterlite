pub(super) mod generation;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::user_roles::UserRole;
use betterlite_core::budget_reset::ResetClocks;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::identity_rows::Payload;
use betterlite_error::proxy_enums::special_proxy_strings::LITELLM_PROXY_ADMIN_NAME;
use betterlite_server_base::key_fields::decode::decode_group;
use betterlite_server_management::key_create_caller::CreateCaller;
use betterlite_server_management::object_permissions::update::set_object_permission;
use betterlite_server_management::organization_members::service::add::add_members;
use betterlite_server_management::organization_members::service::{
    AddContext, MemberAccess, MemberAccessError, MemberCaller, MemberDefaults,
};
use betterlite_server_management::organization_members::store::postgres::PostgresMemberStore;
use betterlite_server_management::proxy_request_contracts::user::NewUserRequest;
use betterlite_server_management::scim_projections::directory::Metadata;
use betterlite_server_management::scim_projections::lookups::ScimLookups;
use betterlite_server_management::scim_projections::user::ScimUserSource;
use betterlite_server_management::scim_records::user::User;
use betterlite_server_management::scim_role_settings::data::ScimUserData;
use betterlite_server_management::user_delete::audit::{
    SinkUserAudit, UserAudit as _, UserAuditSubject,
};
use betterlite_server_management::user_fields::duplicates::PostgresDuplicateLookup;
use betterlite_server_management::user_fields::membership::{
    OrganizationAddCall, OrganizationAddError, OrganizationMemberAdder,
};
use betterlite_server_management::user_fields::projections::PostgresUserTeams;
use betterlite_server_management::user_management::fields::Fields;
use betterlite_server_management::user_management::{
    CreateEffects, CreateRun, CreateSettings, new_user,
};
use chrono::Utc;
use jiff::tz::TimeZoneDatabase;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use self::generation::WriteError;
use super::Session;
use super::error::LifecycleError;
use crate::state::audit_sink;

#[derive(Serialize)]
struct Signup {
    user_id: String,
    user_email: Option<String>,
    user_alias: Option<String>,
    teams: Option<Vec<String>>,
    metadata: Metadata,
    user_role: UserRole,
    auto_create_key: bool,
}

#[derive(Deserialize)]
struct Created {
    user_id: String,
    user_email: Option<String>,
    user_alias: Option<String>,
    metadata: Option<Payload>,
    teams: Option<Vec<String>>,
}

impl Session<'_> {
    pub(super) async fn create(
        &self,
        id: String,
        data: ScimUserData,
        metadata: Metadata,
        role: UserRole,
    ) -> Result<User, LifecycleError> {
        let signup = Signup {
            user_id: id,
            user_email: data.user_email,
            user_alias: data.user_alias,
            teams: (!data.teams.is_empty()).then_some(data.teams),
            metadata,
            user_role: role,
            auto_create_key: false,
        };
        let request = NewUserRequest::from_value(&serde_json::to_value(signup)?)?;
        let created = self.run_signup(&request).await?;
        let source = ScimUserSource {
            user_id: &created.user_id,
            user_email: created.user_email.as_deref(),
            user_alias: created.user_alias.as_deref(),
            metadata: created.metadata.as_ref().map(|value| &value.0),
            teams: created.teams.as_deref().unwrap_or_default(),
            created_at: None,
            updated_at: None,
        };
        let lookups = ScimLookups { store: self.store };
        Ok(lookups.project_stored_user(&source).await?.user)
    }

    async fn run_signup(&self, request: &NewUserRequest) -> Result<Created, LifecycleError> {
        let fields = Fields::from([(
            "user_role".to_owned(),
            JsonData::String(UserRole::ProxyAdmin.to_string()),
        )]);
        let auth = UserAPIKeyAuth::construct(AuthInput::Dict(fields))?;
        let caller = CreateCaller::from_auth(&auth)?;
        let config = &self.service.state.config.sections;
        let zones = TimeZoneDatabase::from_env();
        let now = Utc::now();
        let settings = CreateSettings {
            fields: &config.user_fields,
            defaults: config
                .auth_user_lookup
                .default_internal_user_params
                .as_ref(),
            teams: &config.default_user_teams,
            reset: &config.budget_reset,
            clocks: ResetClocks {
                reset_now: now,
                calendar_now: now,
                calendar_timezone: None,
            },
            zones: &zones,
        };
        let run = CreateRun {
            effects: self,
            duplicates: Some(&PostgresDuplicateLookup { store: self.store }),
            team_rows: &PostgresUserTeams { store: self.store },
            team_adder: self.service.members.add.as_ref(),
            org_adder: self,
            auth: &auth,
            caller: &caller,
            settings,
        };
        let result = Box::pin(new_user(&run, request))
            .await
            .map_err(|source| LifecycleError::Create(Box::new(source)))?;
        Ok(decode_group(&result)?)
    }
}

#[async_trait]
impl CreateEffects for Session<'_> {
    type Error = WriteError;

    async fn object_permission(&self, fields: &mut Fields) -> Result<(), WriteError> {
        let availability = Availability::default();
        let client = PrismaClient {
            writer: self.store,
            reader: self.store,
            availability: &availability,
        };
        set_object_permission(fields, Some(client), &[]).await?;
        Ok(())
    }

    async fn generate_user(&self, fields: &Fields) -> Result<Fields, WriteError> {
        generation::insert(self, fields).await
    }

    // SCIM never requests invitations. Only the creation audit applies to this principal.
    fn schedule_hook(&self, _request: &NewUserRequest, response: &Fields, auth: &UserAPIKeyAuth) {
        let Some(JsonData::String(id)) = response.get("user_id") else {
            return;
        };
        let parts = audit_sink::Slot::parts(&self.service.state);
        let audit = SinkUserAudit {
            sink: Arc::clone(&parts.sink),
            spawner: Arc::clone(&parts.spawner),
            litellm_proxy_admin_name: Some(LITELLM_PROXY_ADMIN_NAME.to_owned()),
        };
        if !audit.enabled() {
            return;
        }
        let store = self.store.clone();
        let user_id = id.clone();
        let principal = auth.clone();
        parts.spawner.spawn(Box::pin(async move {
            let result = async {
                let caller = CreateCaller::from_auth(&principal)?;
                let user = ScimLookups { store: &store }
                    .check_user_exists(&user_id)
                    .await?;
                audit.schedule_created(&UserAuditSubject {
                    user: &user,
                    caller: &caller.identity(),
                    changed_by: caller.user_id.as_deref(),
                })?;
                Ok::<(), LifecycleError>(())
            }
            .await;
            if let Err(error) = result {
                tracing::warn!(%error, "SCIM user creation audit failed");
            }
        }));
    }
}

#[async_trait]
impl OrganizationMemberAdder for Session<'_> {
    async fn add_member(&self, call: OrganizationAddCall<'_>) -> Result<(), OrganizationAddError> {
        let admin = CreateCaller::from_auth(call.caller).map_err(|error| OrganizationAddError {
            message: error.to_string(),
        })?;
        let caller = MemberCaller {
            admin_view: admin.is_proxy_admin(),
            user_id: admin.user_id,
            user_role: admin.user_role.map(|role| role.to_string()),
        };
        let sections = &self.service.state.config.sections;
        let defaults = MemberDefaults {
            settings: sections.member_row_write.clone(),
            params: sections
                .auth_user_lookup
                .default_internal_user_params
                .clone(),
        };
        let context = AddContext {
            store: Some(&PostgresMemberStore::new(self.store)),
            access: self,
            caller: &caller,
            defaults: &defaults,
        };
        add_members(&context, call.request)
            .await
            .map_err(|error| OrganizationAddError {
                message: error.to_string(),
            })?;
        Ok(())
    }
}

// Defaults can enroll a new user in organizations. Only the internal SCIM admin can do this.
#[async_trait]
impl MemberAccess for Session<'_> {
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
