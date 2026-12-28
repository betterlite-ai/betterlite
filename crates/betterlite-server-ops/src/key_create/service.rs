use std::collections::BTreeMap;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::team_rows::archived::LiteLLMTeamTableCachedObj;
use chrono::{DateTime, Utc};
use secrecy::SecretString;

use betterlite_server_base::key_fields::decode::TypedValue;
use betterlite_server_base::key_fields::request::GenerateKeyRequest;
use betterlite_server_base::key_fields::response::GenerateKeyResponse;
use betterlite_server_base::key_fields::values::Amount;
use betterlite_server_management::key_events::types::GeneratedEvent;
use betterlite_server_management::key_patch_fields::accessors::requested_end_user_budget_id;

use super::custom_key::guard_custom_key;
use super::effects::{CreateEvents, KeyCreateEffects};
use super::error::KeyCreateError;
use super::fields;
use super::guards::{
    Requested, create_soft_budget, guard_delegation, guard_request, guard_resources, guard_routes,
    guard_service_account,
};
use super::organization::guard_organization;
use super::payload;
use super::settings::CreateSettings;
use betterlite_server_management::key_create_caller::CreateCaller;

// the response plus the soft budget, which GenerateKeyResponse has no generate group for
pub struct CreatedKey {
    pub response: GenerateKeyResponse,
    pub soft_budget: Option<Amount>,
}

pub struct CreateRun<'run> {
    pub settings: CreateSettings<'run>,
    pub caller: &'run CreateCaller,
    pub principal: &'run Principal,
    pub team: Option<&'run LiteLLMTeamTableCachedObj>,
    pub changed_by: Option<&'run str>,
    pub now: DateTime<Utc>,
    pub effects: &'run dyn KeyCreateEffects,
    pub events: &'run dyn CreateEvents,
}

pub async fn create_key(
    run: &CreateRun<'_>,
    mut data: GenerateKeyRequest,
) -> Result<CreatedKey, KeyCreateError> {
    guard_create(run, &data).await?;
    let (is_ui_team_key, soft_budget_id) = prepare_limits(run, &mut data).await?;
    let fields = build_fields(run, &data, is_ui_team_key, soft_budget_id.as_deref()).await?;
    let input = fields::generate_input(&data, &fields)?;
    let row = run.effects.persist(&input).await?;
    let created = respond(&data, row)?;
    run.events.schedule_generated(
        GeneratedEvent {
            data,
            response: created.response.clone(),
        },
        run.caller.key_event_caller(),
        run.changed_by,
    );
    Ok(created)
}

async fn guard_create(
    run: &CreateRun<'_>,
    data: &GenerateKeyRequest,
) -> Result<(), KeyCreateError> {
    guard_request(run, data)?;
    run.effects
        .end_user_budget(requested_end_user_budget_id(&data.base).as_deref())
        .await?;
    run.effects.output_token_estimates(data).await?;
    run.effects.batch_limits(data).await?;
    guard_service_account(
        run,
        data.base.base.metadata.as_ref().and_then(Option::as_ref),
        data.base
            .base
            .team_id
            .as_ref()
            .and_then(Option::as_ref)
            .is_some(),
    )
    .await
}

async fn prepare_limits(
    run: &CreateRun<'_>,
    data: &mut GenerateKeyRequest,
) -> Result<(bool, Option<String>), KeyCreateError> {
    let requested = Requested::capture(data);
    payload::apply_defaults(data, run.settings.defaults);
    payload::apply_upperbound(
        data,
        run.settings.upperbounds,
        run.now,
        run.settings.database_tz,
    )?;
    let is_ui_team_key = guard_delegation(run, data, &requested)?;
    run.effects.custom_policy(data).await?;
    let soft_budget_id = create_soft_budget(run, data).await?;
    Ok((is_ui_team_key, soft_budget_id))
}

async fn build_fields(
    run: &CreateRun<'_>,
    data: &GenerateKeyRequest,
    is_ui_team_key: bool,
    soft_budget_id: Option<&str>,
) -> Result<BTreeMap<String, JsonData>, KeyCreateError> {
    // the created_by stamp runs only for a caller with a user_id; there is no admin fallback here
    let created_by = run.caller.user_id.as_deref();
    let requested_budget_id = data.base.key_fields.budget_id.clone().flatten();
    let stored = payload::stored_fields(data)?;
    let mut fields = payload::finalize_fields(
        data,
        stored,
        soft_budget_id.or(requested_budget_id.as_deref()),
        created_by,
    );
    guard_routes(&fields, run.caller, is_ui_team_key)?;
    guard_resources(run, &mut fields).await?;
    guard_custom_key(run, data)?;
    guard_organization(run, data).await?;
    Ok(fields)
}

fn respond(
    data: &GenerateKeyRequest,
    row: BTreeMap<String, JsonData>,
) -> Result<CreatedKey, KeyCreateError> {
    let mut response = GenerateKeyResponse::read(&TypedValue {
        json: JsonData::Object(row),
    })?;
    response.response.token = response
        .response
        .token_id
        .clone()
        .map(|id| id.map(SecretString::from));
    Ok(CreatedKey {
        response,
        soft_budget: data.generate.soft_budget.flatten(),
    })
}
