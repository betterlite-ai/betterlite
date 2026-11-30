use std::collections::BTreeMap;

use betterlite_config::sections::key_create::DefaultKeyGenerateParams;
use betterlite_config::sections::key_limit_policy::UpperboundKeyGenerateParams;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::identity_rows::Payload;
use chrono::{DateTime, Utc};
use jiff::tz::TimeZoneDatabase;

use crate::key_fields::request::GenerateKeyRequest;
use crate::key_fields::values::Amount;
use crate::key_limit_policy::request::KeyLimitRequest;
use crate::key_limit_policy::upperbound::{TimeContext, enforce_upperbound};
use crate::key_policy_fields::generate::resolved_key_type;
use crate::key_policy_fields::key_type::handle_key_type;
use crate::management_guards::metadata::update_metadata_fields;

use super::error::KeyCreateError;

// default_key_generate_params fills a flattened None, except that budget_duration needs the field to be absent
pub fn apply_defaults(data: &mut GenerateKeyRequest, defaults: Option<&DefaultKeyGenerateParams>) {
    let Some(defaults) = defaults else {
        return;
    };
    fill_budget_defaults(data, defaults);
    fill_text_defaults(data, defaults);
    fill_numeric_defaults(data, defaults);
    fill_collection_defaults(data, defaults);
}

fn fill_budget_defaults(data: &mut GenerateKeyRequest, defaults: &DefaultKeyGenerateParams) {
    let base = &mut data.base.base;
    if base.max_budget.as_ref().and_then(Option::as_ref).is_none()
        && let Some(value) = defaults.max_budget
    {
        base.max_budget = Some(Some(Amount(value)));
    }
    if base.budget_duration.is_none()
        && let Some(value) = &defaults.budget_duration
    {
        base.budget_duration = Some(Some(value.clone()));
    }
}

fn fill_text_defaults(data: &mut GenerateKeyRequest, defaults: &DefaultKeyGenerateParams) {
    let base = &mut data.base.base;
    for (target, default) in [
        (&mut base.user_id, defaults.user_id.as_deref()),
        (&mut base.team_id, defaults.team_id.as_deref()),
        (&mut base.duration, defaults.duration.as_deref()),
    ] {
        if target.as_ref().and_then(Option::as_ref).is_none()
            && let Some(value) = default
        {
            *target = Some(Some(value.to_owned()));
        }
    }
}

fn fill_numeric_defaults(data: &mut GenerateKeyRequest, defaults: &DefaultKeyGenerateParams) {
    let base = &mut data.base.base;
    for (target, default) in [
        (
            &mut base.max_parallel_requests,
            defaults.max_parallel_requests,
        ),
        (&mut base.tpm_limit, defaults.tpm_limit),
        (&mut base.rpm_limit, defaults.rpm_limit),
    ] {
        if target.as_ref().and_then(Option::as_ref).is_none()
            && let Some(value) = default
        {
            *target = Some(Some(value));
        }
    }
}

fn fill_collection_defaults(data: &mut GenerateKeyRequest, defaults: &DefaultKeyGenerateParams) {
    let base = &mut data.base.base;
    // the source reads the pydantic attribute, so an omitted list or map is the empty default too
    let models_are_empty = match &base.models {
        None => true,
        Some(Some(models)) => models.is_empty(),
        Some(None) => false,
    };
    if models_are_empty && let Some(models) = &defaults.models {
        base.models = Some(Some(models.clone()));
    }
    let metadata_is_empty = match &base.metadata {
        None => true,
        Some(Some(payload)) => payload.0.is_empty(),
        Some(None) => false,
    };
    if metadata_is_empty && let Some(metadata) = &defaults.metadata {
        base.metadata = Some(Some(Payload(metadata.clone())));
    }
}

// _enforce_upperbound_key_params(data, fill_defaults=True), with every answered value written back
pub fn apply_upperbound(
    data: &mut GenerateKeyRequest,
    params: Option<&UpperboundKeyGenerateParams>,
    now: DateTime<Utc>,
    database: &TimeZoneDatabase,
) -> Result<(), KeyCreateError> {
    let request = KeyLimitRequest::from(&*data);
    let time = TimeContext {
        now,
        timezone: None,
        database,
    };
    let values = enforce_upperbound(&request, params, true, &time)?;
    let base = &mut data.base.base;
    if let Some(amount) = values.max_budget {
        base.max_budget = Some(Some(amount));
    }
    if let Some(value) = values.max_parallel_requests {
        base.max_parallel_requests = Some(Some(value));
    }
    if let Some(value) = values.tpm_limit {
        base.tpm_limit = Some(Some(value));
    }
    if let Some(value) = values.rpm_limit {
        base.rpm_limit = Some(Some(value));
    }
    if let Some(value) = values.duration {
        base.duration = Some(Some(value));
    }
    if let Some(value) = values.budget_duration {
        base.budget_duration = Some(Some(value));
    }
    Ok(())
}

// data.model_dump(exclude_unset=True, exclude_none=True), then the two metadata-move loops
pub fn stored_fields(
    data: &GenerateKeyRequest,
) -> Result<BTreeMap<String, JsonData>, KeyCreateError> {
    let mut fields = data.project()?.supplied;
    fields.retain(|_name, value| !matches!(value, JsonData::Null));
    if let Some(JsonData::Object(permission)) = fields.get_mut("object_permission") {
        permission.retain(|_name, value| !matches!(value, JsonData::Null));
    }
    update_metadata_fields(&mut fields)?;
    Ok(fields)
}

// handle_key_type, then the budget renames and the created_by stamp, exactly the source's order
pub fn finalize_fields(
    data: &GenerateKeyRequest,
    fields: BTreeMap<String, JsonData>,
    budget_id: Option<&str>,
    created_by: Option<&str>,
) -> BTreeMap<String, JsonData> {
    let mut fields = handle_key_type(resolved_key_type(data), fields);
    if let Some(value) = fields.remove("max_budget") {
        fields.insert("key_max_budget".to_owned(), value);
    }
    if let Some(id) = budget_id {
        fields.insert("budget_id".to_owned(), JsonData::String(id.to_owned()));
    }
    if let Some(value) = fields.remove("budget_duration") {
        fields.insert("key_budget_duration".to_owned(), value);
    }
    if let Some(user) = created_by {
        fields.insert("created_by".to_owned(), JsonData::String(user.to_owned()));
        fields.insert("updated_by".to_owned(), JsonData::String(user.to_owned()));
    }
    fields
}

// the operator defaults fill only the permission fields the caller left unset
pub fn merge_permission_defaults(
    fields: &mut BTreeMap<String, JsonData>,
    defaults: Option<&DefaultKeyGenerateParams>,
) {
    let Some(permission_defaults) = defaults.and_then(|params| params.object_permission.as_ref())
    else {
        return;
    };
    match fields.get_mut("object_permission") {
        None => {
            fields.insert(
                "object_permission".to_owned(),
                JsonData::Object(permission_defaults.clone()),
            );
        }
        Some(JsonData::Object(permission)) => {
            for (name, value) in permission_defaults {
                permission
                    .entry(name.clone())
                    .or_insert_with(|| value.clone());
            }
        }
        Some(
            JsonData::Null
            | JsonData::Bool(_)
            | JsonData::Number(_)
            | JsonData::String(_)
            | JsonData::Array(_),
        ) => {}
    }
}

#[must_use]
pub fn text_of(value: Option<&JsonData>) -> Option<String> {
    let value = value?;
    let JsonData::String(text) = value else {
        return None;
    };
    Some(text.clone())
}
