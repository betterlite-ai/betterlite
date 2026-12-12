use std::error::Error;

use async_trait::async_trait;
use axum::http::StatusCode;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sections::budget_reset::BudgetResetSettings;
use betterlite_config::sections::{default_user_teams, user_fields};
use betterlite_core::budget_reset::ResetClocks;
use betterlite_server_base::key_fields::decode::decode_group;
use betterlite_server_base::management_guards::duration::validate_budget_duration;
use jiff::tz::TimeZoneDatabase;

use crate::key_create_caller::CreateCaller;
use crate::key_delegation::permissions::check_permissions_access;
use crate::key_delegation::request::Sent;
use crate::proxy_request_contracts::user::NewUserRequest;
use crate::user_fields::duplicates::{
    DuplicateField, DuplicateUserLookup, check_duplicate_user_field,
};
use crate::user_fields::membership::{OrganizationMemberAdder, TeamMemberAdder};
use crate::user_fields::new_user::update_new_user_params;
use crate::user_fields::projections::UserTeamRow;

use self::enrollment::{Enrollment, enroll, selection};
use self::error::CreateError;
use self::fields::{FieldError, Fields, request_fields, response_fields};

pub mod enrollment;
pub mod error;
pub mod fields;
mod tests;

#[async_trait]
pub trait CreateEffects: Send + Sync {
    type Error: Error + Send + Sync + 'static;
    async fn object_permission(&self, fields: &mut Fields) -> Result<(), Self::Error>;
    async fn generate_user(&self, fields: &Fields) -> Result<Fields, Self::Error>;
    fn schedule_hook(&self, request: &NewUserRequest, response: &Fields, auth: &UserAPIKeyAuth);
}

pub struct CreateSettings<'settings> {
    pub fields: &'settings user_fields::Settings,
    pub defaults: Option<&'settings DefaultUserParams>,
    pub teams: &'settings default_user_teams::Settings,
    pub reset: &'settings BudgetResetSettings,
    pub clocks: ResetClocks<'settings>,
    pub zones: &'settings TimeZoneDatabase,
}

pub struct CreateRun<'run, Effects> {
    pub effects: &'run Effects,
    pub duplicates: Option<&'run dyn DuplicateUserLookup>,
    pub team_rows: &'run dyn UserTeamRow,
    pub team_adder: &'run dyn TeamMemberAdder,
    pub org_adder: &'run dyn OrganizationMemberAdder,
    pub auth: &'run UserAPIKeyAuth,
    pub caller: &'run CreateCaller,
    pub settings: CreateSettings<'run>,
}

pub async fn new_user<Effects>(
    run: &CreateRun<'_, Effects>,
    request: &NewUserRequest,
) -> Result<Fields, CreateError<Effects::Error>>
where
    Effects: CreateEffects,
{
    validate(run, request).await?;
    let mut fields = request_fields(request)?;
    update_new_user_params(
        run.settings.fields,
        run.settings.defaults,
        &mut fields,
        request.user_role,
    );
    run.effects
        .object_permission(&mut fields)
        .await
        .map_err(CreateError::Effect)?;
    let mut plan: Enrollment = decode_group(&fields).map_err(FieldError::from)?;
    let defaults = if request.teams.is_none() {
        run.settings.teams.teams.check()
    } else {
        None
    };
    plan.teams = selection(request, defaults);
    fields.remove("password");
    fields.remove("organizations");
    let response = run
        .effects
        .generate_user(&fields)
        .await
        .map_err(CreateError::Effect)?;
    let attached = enroll(run, request, &plan, &response).await?;
    let validated = response_fields(response, attached)?;
    run.effects.schedule_hook(request, &validated, run.auth);
    Ok(validated)
}

async fn validate<Effects>(
    run: &CreateRun<'_, Effects>,
    request: &NewUserRequest,
) -> Result<(), CreateError<Effects::Error>>
where
    Effects: CreateEffects,
{
    if run.duplicates.is_none() {
        return Err(CreateError::NoDatabase);
    }
    validate_budget_duration(
        request
            .base
            .budget_duration
            .as_ref()
            .and_then(Option::as_deref),
        StatusCode::BAD_REQUEST,
        run.settings.reset,
        run.settings.clocks,
        run.settings.zones,
    )?;
    check_duplicate_user_field(
        run.duplicates,
        DuplicateField::Id,
        request.base.user_id.as_ref().and_then(Option::as_deref),
    )
    .await?;
    check_duplicate_user_field(
        run.duplicates,
        DuplicateField::Email,
        request.user_email.as_deref(),
    )
    .await?;
    authorize(request, run.caller)
}

fn authorize<Effect>(
    request: &NewUserRequest,
    caller: &CreateCaller,
) -> Result<(), CreateError<Effect>>
where
    Effect: Error + 'static,
{
    if matches!(
        request.user_role,
        Some(UserRole::ProxyAdmin | UserRole::ProxyAdminViewer)
    ) && !caller.is_proxy_admin()
    {
        return Err(CreateError::AdministrativeRole {
            attempted: request.user_role,
            caller: caller.user_role,
        });
    }
    check_permissions_access(
        &Sent {
            supplied: request.base.permissions.is_some(),
            value: request.base.permissions.clone().flatten(),
        },
        caller.delegation_caller(false),
    )?;
    Ok(())
}
