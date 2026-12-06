use std::collections::{BTreeMap, BTreeSet};

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_models::decisions::Json;
use betterlite_server_base::key_fields::values::LiteLLMObjectPermissionBase;
use serde::Serialize;

use crate::member_request_contracts::organization::OrganizationUpdateRequestV2;
use crate::member_request_contracts::organization::PresentFields as _;

use super::error::PatchError;

pub const ALIAS_FIELD: &str = "organization_alias";
pub const MODELS_FIELD: &str = "models";
pub const METADATA_FIELD: &str = "metadata";
pub const PERMISSION_FIELD: &str = "object_permission";

pub enum PermissionChange {
    Unchanged,
    Cleared,
    Upsert(BTreeMap<String, JsonData>),
}

pub struct Projection {
    pub budget_updates: BTreeMap<String, JsonData>,
    pub organization_updates: BTreeMap<String, JsonData>,
    pub permission: PermissionChange,
}

// _BUDGET_SETTABLE_FIELDS intersect the v2 request: the only budget columns this body can carry
fn budget_updates(
    request: &OrganizationUpdateRequestV2,
    present: &BTreeSet<String>,
) -> Result<BTreeMap<String, JsonData>, PatchError> {
    let mut updates = BTreeMap::new();
    if present.contains("soft_budget") {
        updates.insert(
            String::from("soft_budget"),
            to_json_data(&request.soft_budget)?,
        );
    }
    if present.contains("max_budget") {
        updates.insert(
            String::from("max_budget"),
            to_json_data(&request.max_budget)?,
        );
    }
    if present.contains("max_parallel_requests") {
        updates.insert(
            String::from("max_parallel_requests"),
            to_json_data(&request.max_parallel_requests)?,
        );
    }
    if present.contains("tpm_limit") {
        updates.insert(String::from("tpm_limit"), to_json_data(&request.tpm_limit)?);
    }
    if present.contains("rpm_limit") {
        updates.insert(String::from("rpm_limit"), to_json_data(&request.rpm_limit)?);
    }
    if present.contains("model_max_budget") {
        updates.insert(
            String::from("model_max_budget"),
            to_json_data(&request.model_max_budget)?,
        );
    }
    if present.contains("budget_duration") {
        updates.insert(
            String::from("budget_duration"),
            to_json_data(&request.budget_duration)?,
        );
    }
    Ok(updates)
}

// _ORG_COLUMN_FIELDS plus metadata: present metadata replaces the whole column, null becomes {}
fn organization_updates(
    request: &OrganizationUpdateRequestV2,
    present: &BTreeSet<String>,
) -> BTreeMap<String, JsonData> {
    let mut updates = BTreeMap::new();
    if present.contains(ALIAS_FIELD) {
        updates.insert(
            String::from(ALIAS_FIELD),
            request
                .organization_alias
                .as_ref()
                .map_or(JsonData::Null, |alias| JsonData::String(alias.clone())),
        );
    }
    if present.contains(MODELS_FIELD) {
        updates.insert(
            String::from(MODELS_FIELD),
            request.models.as_ref().map_or(JsonData::Null, |models| {
                JsonData::Array(
                    models
                        .iter()
                        .map(|model| JsonData::String(model.clone()))
                        .collect(),
                )
            }),
        );
    }
    if present.contains(METADATA_FIELD) {
        updates.insert(
            String::from(METADATA_FIELD),
            JsonData::Object(request.metadata.clone().unwrap_or_default()),
        );
    }
    updates
}

fn permission_change(
    request: &OrganizationUpdateRequestV2,
    present: &BTreeSet<String>,
) -> Result<PermissionChange, PatchError> {
    if !present.contains(PERMISSION_FIELD) {
        return Ok(PermissionChange::Unchanged);
    }
    match &request.object_permission {
        None => Ok(PermissionChange::Cleared),
        Some(base) => permission_fields(base).map(PermissionChange::Upsert),
    }
}

// LiteLLM's model_dump(exclude_none=True): a field sent as null never reaches the permission record
pub(crate) fn permission_fields(
    base: &LiteLLMObjectPermissionBase,
) -> Result<BTreeMap<String, JsonData>, PatchError> {
    let text = serde_json::to_string(base)?;
    let value: Json = serde_json::from_str(&text)?;
    let Json::Object(fields) = value else {
        return Err(PatchError::PermissionShape);
    };
    let mut kept = BTreeMap::new();
    for (name, value) in fields {
        if matches!(value, Json::Null) {
            continue;
        }
        kept.insert(name, to_json_data(&value)?);
    }
    Ok(kept)
}

pub fn project(request: &OrganizationUpdateRequestV2) -> Result<Projection, PatchError> {
    let present = request.fields_set();
    Ok(Projection {
        budget_updates: budget_updates(request, present)?,
        organization_updates: organization_updates(request, present),
        permission: permission_change(request, present)?,
    })
}

pub(crate) fn to_json_data<T>(value: &T) -> Result<JsonData, PatchError>
where
    T: Serialize + ?Sized,
{
    match serde_json::to_string(value) {
        Ok(text) => Ok(serde_json::from_str(&text)?),
        Err(error) => Err(PatchError::Json(error)),
    }
}
