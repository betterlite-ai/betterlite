use std::collections::BTreeMap;
use std::error::Error;

use betterlite_auth::resolved_key::auth::AuthError as CallerAuthError;
use betterlite_auth::user_roles::UserRole;
use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_config::sso_user_sync::Settings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use betterlite_db::identity_rows::user::LiteLLMUserTable;
use betterlite_server_base::key_fields::base::GenerateRequestBase;
use betterlite_server_base::key_fields::values::Amount;

use crate::key_create_caller::CreateCaller;
use crate::proxy_request_contracts::user::NewUserRequest;
use crate::scim_access_reconciliation::membership::proxy_admin;
use crate::user_management::error::CreateError;
use crate::user_management::fields::Fields;
use crate::user_management::{CreateEffects, CreateRun, CreateSettings, new_user};

use super::identity::{SsoUserIdentity, sso_user_alias};
use super::values::{SsoUserDefinedValues, SsoValuesError, insert_values};

const USER_KEYS: [&str; 9] = [
    "user_id",
    "user_email",
    "user_alias",
    "user_role",
    "max_budget",
    "budget_duration",
    "sso_user_id",
    "models",
    "teams",
];

#[derive(Debug)]
pub struct SsoInsertOutcome {
    pub user: Option<LiteLLMUserTable>,
    pub values: Option<SsoUserDefinedValues>,
}

#[derive(Debug)]
pub struct SsoInsertFailure<Effect> {
    pub error: SsoInsertError<Effect>,
    pub values: Option<SsoUserDefinedValues>,
}

#[derive(Debug, thiserror::Error)]
pub enum SsoInsertError<Effect> {
    #[error("result_openid is None")]
    MissingIdentity,
    #[error("user_defined_values is None")]
    MissingValues,
    #[error(transparent)]
    Values(#[from] SsoValuesError),
    #[error("user_role {role} is not a role /user/new accepts")]
    Role { role: String },
    #[error("the proxy admin identity could not be built")]
    Auth(#[source] CallerAuthError),
    #[error("the proxy admin caller could not be built")]
    Caller(#[source] serde_json::Error),
    #[error("the created user could not be read")]
    Decode(#[source] serde_json::Error),
    #[error("user creation failed: {0}")]
    Create(#[source] CreateError<Effect>),
}

// insert_sso_user: the defaults overlay and role fallback happen here, then B056 creates the user without an API key.
pub async fn insert_sso_user<Effects>(
    run: &CreateRun<'_, Effects>,
    identity: SsoUserIdentity<'_>,
    values: Option<&SsoUserDefinedValues>,
    settings: &Settings,
) -> Result<SsoInsertOutcome, Box<SsoInsertFailure<Effects::Error>>>
where
    Effects: CreateEffects,
{
    if identity.openid().is_none() {
        return Err(Box::new(SsoInsertFailure {
            error: SsoInsertError::MissingIdentity,
            values: values.cloned(),
        }));
    }
    let Some(carried) = values else {
        return Err(Box::new(SsoInsertFailure {
            error: SsoInsertError::MissingValues,
            values: None,
        }));
    };
    let merged = match insert_values(carried, settings) {
        Ok(merged) => merged,
        Err(error) => {
            return Err(Box::new(SsoInsertFailure {
                error: SsoInsertError::Values(error),
                values: Some(carried.clone()),
            }));
        }
    };
    let Some(role) = accepted_role(merged.user_role.as_deref()) else {
        let role = merged.user_role.clone().unwrap_or_default();
        return Err(Box::new(SsoInsertFailure {
            error: SsoInsertError::Role { role },
            values: Some(merged),
        }));
    };
    let request = new_user_request(identity, &merged, role);
    let defaults = settings.default_internal_user_params.as_ref();
    match run_new_user(run, &request, defaults).await {
        Ok(fields) => created_outcome(&fields, merged),
        Err(error) => Err(Box::new(SsoInsertFailure {
            error,
            values: Some(merged),
        })),
    }
}

fn created_outcome<Effect>(
    fields: &Fields,
    values: SsoUserDefinedValues,
) -> Result<SsoInsertOutcome, Box<SsoInsertFailure<Effect>>>
where
    Effect: Error + Send + Sync + 'static,
{
    match created_user(fields) {
        Ok(user) => Ok(SsoInsertOutcome {
            user: Some(user),
            values: Some(values),
        }),
        Err(error) => Err(Box::new(SsoInsertFailure {
            error: SsoInsertError::Decode(error),
            values: Some(values),
        })),
    }
}

async fn run_new_user<Effects>(
    run: &CreateRun<'_, Effects>,
    request: &NewUserRequest,
    defaults: Option<&DefaultUserParams>,
) -> Result<Fields, SsoInsertError<Effects::Error>>
where
    Effects: CreateEffects,
{
    let auth = proxy_admin().map_err(SsoInsertError::Auth)?;
    let caller = CreateCaller::from_auth(&auth).map_err(SsoInsertError::Caller)?;
    let rebuilt = CreateRun {
        effects: run.effects,
        duplicates: run.duplicates,
        team_rows: run.team_rows,
        team_adder: run.team_adder,
        org_adder: run.org_adder,
        auth: &auth,
        caller: &caller,
        settings: CreateSettings {
            fields: run.settings.fields,
            defaults,
            teams: run.settings.teams,
            reset: run.settings.reset,
            clocks: run.settings.clocks,
            zones: run.settings.zones,
        },
    };
    new_user(&rebuilt, request)
        .await
        .map_err(SsoInsertError::Create)
}

// new_user's request: auto_create_key false, sso_user_id equal to the user id, and the provider as metadata.
fn new_user_request(
    identity: SsoUserIdentity<'_>,
    values: &SsoUserDefinedValues,
    role: UserRole,
) -> NewUserRequest {
    let provider = identity
        .openid()
        .and_then(|openid| openid.provider.as_deref());
    let mut base = request_base(&values.user_id, provider);
    base.budget_duration = values.budget_duration.clone().map(Some);
    NewUserRequest {
        base,
        max_budget: values.max_budget.map(Amount),
        user_email: values.user_email.as_deref().map(str::to_lowercase),
        user_alias: sso_user_alias(identity),
        user_role: Some(role),
        teams: None,
        auto_create_key: false,
        send_invite_email: None,
        sso_user_id: Some(values.user_id.clone()),
        organizations: None,
        password: None,
    }
}

// NewUserRequest.user_role's Literal: the four roles its pydantic model accepts.
fn accepted_role(role: Option<&str>) -> Option<UserRole> {
    let parsed: UserRole = role?.parse().ok()?;
    match parsed {
        UserRole::ProxyAdmin
        | UserRole::ProxyAdminViewer
        | UserRole::InternalUser
        | UserRole::InternalUserViewer => Some(parsed),
        UserRole::OrgAdmin | UserRole::Team | UserRole::Customer => None,
    }
}

fn request_base(user_id: &str, provider: Option<&str>) -> GenerateRequestBase {
    GenerateRequestBase {
        key_alias: None,
        duration: None,
        models: None,
        spend: None,
        max_budget: None,
        user_id: Some(Some(user_id.to_owned())),
        team_id: None,
        agent_id: None,
        max_parallel_requests: None,
        metadata: Some(Some(Payload(BTreeMap::from([(
            String::from("auth_provider"),
            provider.map_or(JsonData::Null, |text| JsonData::String(text.to_owned())),
        )])))),
        tpm_limit: None,
        rpm_limit: None,
        budget_duration: None,
        budget_limits: None,
        allowed_cache_controls: None,
        config: None,
        permissions: None,
        model_max_budget: None,
        budget_fallbacks: None,
        model_rpm_limit: None,
        model_tpm_limit: None,
        mcp_rpm_limit: None,
        tag_rpm_limit: None,
        guardrails: None,
        policies: None,
        prompts: None,
        blocked: None,
        aliases: None,
        object_permission: None,
    }
}

fn created_user(fields: &Fields) -> Result<LiteLLMUserTable, serde_json::Error> {
    let selected: BTreeMap<&str, &JsonData> = USER_KEYS
        .iter()
        .filter_map(|key| fields.get(*key).map(|value| (*key, value)))
        .collect();
    serde_json::from_value(serde_json::to_value(selected)?)
}
