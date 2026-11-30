use std::collections::BTreeMap;

use betterlite_db::budget_permission_rows::JsonData;
use rust_decimal::Decimal;
use secrecy::ExposeSecret as _;

use crate::key_fields::request::GenerateKeyRequest;
use crate::key_persistence::input::{ArgsMap, GenerateKeyInput, TableName};

use super::error::KeyCreateError;
use super::payload::text_of;

// the typed request's model list names models, so a non-string entry is the wrong type for the column
fn model_names(models: Option<&Vec<JsonData>>) -> Result<Vec<String>, KeyCreateError> {
    let Some(models) = models else {
        return Ok(Vec::new());
    };
    let mut names = Vec::with_capacity(models.len());
    for model in models {
        let JsonData::String(name) = model else {
            return Err(KeyCreateError::WrongType { field: "models" });
        };
        names.push(name.clone());
    }
    Ok(names)
}

pub fn strings_of(
    value: Option<&JsonData>,
    field: &'static str,
) -> Result<Vec<String>, KeyCreateError> {
    match value {
        None | Some(JsonData::Null) => Ok(Vec::new()),
        Some(JsonData::Array(items)) => {
            let mut names = Vec::with_capacity(items.len());
            for item in items {
                let JsonData::String(text) = item else {
                    return Err(KeyCreateError::WrongType { field });
                };
                names.push(text.clone());
            }
            Ok(names)
        }
        Some(
            JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Object(_)
            | JsonData::Array(_),
        ) => Err(KeyCreateError::WrongType { field }),
    }
}

#[must_use]
pub fn object_of(value: Option<&JsonData>) -> Option<BTreeMap<String, JsonData>> {
    let value = value?;
    let JsonData::Object(fields) = value else {
        return None;
    };
    Some(fields.clone())
}

// generate_key_helper_fn(request_type="key", **data_json, table_name="key")
pub fn generate_input(
    data: &GenerateKeyRequest,
    fields: &BTreeMap<String, JsonData>,
) -> Result<GenerateKeyInput, KeyCreateError> {
    // request_type and query_type already default to the key insert; only the table name needs setting
    let defaults = GenerateKeyInput::default();
    let mut input = GenerateKeyInput {
        table_name: Some(TableName::Key),
        ..defaults
    };
    fill_identity(&mut input, data, fields)?;
    fill_limits(&mut input, data, fields)?;
    fill_maps(&mut input, data);
    Ok(input)
}

fn fill_identity(
    input: &mut GenerateKeyInput,
    data: &GenerateKeyRequest,
    fields: &BTreeMap<String, JsonData>,
) -> Result<(), KeyCreateError> {
    let base = &data.base.base;
    let generate = &data.generate;
    input.duration = base.duration.clone().flatten();
    input.models = model_names(base.models.as_ref().and_then(Option::as_ref))?;
    input.user_id = base.user_id.clone().flatten();
    input.team_id = base.team_id.clone().flatten();
    input.agent_id = base.agent_id.clone().flatten();
    input.key_alias = text_of(fields.get("key_alias"));
    input.key = data
        .base
        .key_fields
        .key
        .clone()
        .flatten()
        .map(|secret| secret.expose_secret().to_owned());
    input.blocked = base.blocked.clone().flatten();
    input.send_invite_email = generate.send_invite_email.clone().flatten();
    input.auto_rotate = generate.auto_rotate.clone().flatten();
    input.rotation_interval = generate.rotation_interval.clone().flatten();
    input.organization_id = generate.organization_id.clone().flatten();
    input.project_id = generate.project_id.clone().flatten();
    Ok(())
}

fn fill_limits(
    input: &mut GenerateKeyInput,
    data: &GenerateKeyRequest,
    fields: &BTreeMap<String, JsonData>,
) -> Result<(), KeyCreateError> {
    fill_requested_limits(input, data);
    input.budget_id = text_of(fields.get("budget_id"));
    input.key_type = text_of(fields.get("key_type"));
    input.allowed_routes = strings_of(fields.get("allowed_routes"), "allowed_routes")?;
    input.metadata = ArgsMap(Some(object_of(fields.get("metadata")).unwrap_or_default()));
    input.soft_budget = data
        .generate
        .soft_budget
        .clone()
        .flatten()
        .map(|amount| amount.0);
    input.created_by = text_of(fields.get("created_by"));
    input.updated_by = text_of(fields.get("updated_by"));
    input.object_permission = object_of(fields.get("object_permission"));
    input.object_permission_id = text_of(fields.get("object_permission_id"));
    Ok(())
}

// the limits the typed request carries, copied before the field map adds its own columns
fn fill_requested_limits(input: &mut GenerateKeyInput, data: &GenerateKeyRequest) {
    let base = &data.base.base;
    let key = &data.base.key_fields;
    input.spend = base
        .spend
        .as_ref()
        .and_then(Option::as_ref)
        .map_or(Decimal::ZERO, |amount| amount.0);
    input.max_parallel_requests = base.max_parallel_requests.clone().flatten();
    input.tpm_limit = base.tpm_limit.clone().flatten();
    input.rpm_limit = base.rpm_limit.clone().flatten();
    input.tpd_limit = key.tpd_limit.clone().flatten();
    input.budget_limits = base.budget_limits.clone().flatten();
    input.allowed_cache_controls = base
        .allowed_cache_controls
        .clone()
        .flatten()
        .unwrap_or_default();
    input.key_max_budget = base.max_budget.clone().flatten().map(|amount| amount.0);
    input.key_budget_duration = base.budget_duration.clone().flatten();
    input.access_group_ids = key.access_group_ids.clone().flatten();
    input.router_settings = base
        .router_settings
        .clone()
        .flatten()
        .map(|payload| payload.0);
    input.budget_fallbacks = base.budget_fallbacks.clone().flatten();
}

fn fill_maps(input: &mut GenerateKeyInput, data: &GenerateKeyRequest) {
    let base = &data.base.base;
    input.aliases = ArgsMap(Some(
        base.aliases
            .clone()
            .flatten()
            .map(|payload| payload.0)
            .unwrap_or_default(),
    ));
    input.config = ArgsMap(Some(
        base.config
            .clone()
            .flatten()
            .map(|payload| payload.0)
            .unwrap_or_default(),
    ));
    input.permissions = ArgsMap(Some(
        base.permissions
            .clone()
            .flatten()
            .map(|payload| payload.0)
            .unwrap_or_default(),
    ));
    input.model_max_budget = ArgsMap(Some(
        base.model_max_budget
            .clone()
            .flatten()
            .map(|payload| payload.0)
            .unwrap_or_default(),
    ));
}
