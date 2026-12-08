use std::collections::BTreeMap;

use betterlite_auth::auth_identity::records::Principal;
use betterlite_db::auxiliary_repository::repository::PrismaClient;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::key_user_writes::json_text::{SerdeJsonEncoder, jsonify_object};
use betterlite_db::postgres_store::session::PostgresStore;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::model_registration::merge::update_dictionary;

use crate::member_request_contracts::organization::{
    MANAGEMENT_METADATA_FIELDS, OrganizationTableUpdate, OrganizationTableWithMembers,
};
use crate::organization_patch_v2::projection::{permission_fields, to_json_data};
use crate::organization_patch_v2::response::assemble;
use crate::team_patch::permission::update_object_permission;

use super::error::LegacyError;
use super::state::OrganizationUpdateState;
use super::store::{find_existing, update_organization as update_organization_row};

// LiteLLM_BudgetTable.model_fields: the columns the organization update must never relink
const BUDGET_TABLE_FIELDS: [&str; 12] = [
    "budget_id",
    "soft_budget",
    "max_budget",
    "max_parallel_requests",
    "tpm_limit",
    "rpm_limit",
    "tpd_limit",
    "model_max_budget",
    "budget_duration",
    "allowed_models",
    "temp_budget_increase",
    "temp_budget_expiry",
];
// _BUDGET_SETTABLE_FIELDS: the same model minus its key column
const BUDGET_SETTABLE_FIELDS: [&str; 11] = [
    "soft_budget",
    "max_budget",
    "max_parallel_requests",
    "tpm_limit",
    "rpm_limit",
    "tpd_limit",
    "model_max_budget",
    "budget_duration",
    "allowed_models",
    "temp_budget_increase",
    "temp_budget_expiry",
];
const METADATA_FIELD: &str = "metadata";
const UPDATED_BY_FIELD: &str = "updated_by";
const PERMISSION_FIELD: &str = "object_permission";
const BUDGET_ID_FIELD: &str = "budget_id";
const AMOUNT_FIELDS: [&str; 2] = ["max_budget", "soft_budget"];

// LiteLLM's update_organization: checks, scope, metadata merge, then separate permission, budget and row writes
pub async fn update_organization(
    state: &OrganizationUpdateState,
    principal: &Principal,
    body: &[u8],
) -> Result<OrganizationTableWithMembers, LegacyError> {
    let store = state
        .database
        .as_deref()
        .ok_or(LegacyError::DatabaseNotConnected)?;
    let caller = state.access.caller(principal)?;
    let Some(user_id) = caller.user_id.clone() else {
        return Err(LegacyError::ActorMissing);
    };
    let (flattened, data) = parse_update(state, body)?;
    let updated_by = data.updated_by.clone().unwrap_or(user_id);
    let Some(organization_id) = data.organization_id.clone() else {
        return Err(LegacyError::OrganizationIdRequired);
    };
    state
        .access
        .verify(&organization_id, &caller, store)
        .await?;
    let Some(existing) = find_existing(store, &organization_id).await? else {
        return Err(LegacyError::UpdateNotFound { organization_id });
    };
    let mut payload = update_fields(&data, existing.metadata.as_ref(), updated_by)?;
    if data.object_permission.is_some() {
        apply_permission(
            store,
            &mut payload,
            existing.object_permission_id.as_deref(),
        )
        .await?;
    }
    apply_budget(state, &flattened, existing.budget_id.as_deref(), principal).await?;
    for field in BUDGET_TABLE_FIELDS {
        payload.remove(field);
    }
    let raw = update_organization_row(store, &organization_id, &payload).await?;
    assemble(raw).map_err(|error| LegacyError::Internal(Box::new(error)))
}

fn parse_update(
    state: &OrganizationUpdateState,
    body: &[u8],
) -> Result<(BTreeMap<String, JsonData>, OrganizationTableUpdate), LegacyError> {
    let parsed: Json = serde_json::from_slice(body)?;
    let Json::Object(fields) = parsed else {
        return Err(LegacyError::BodyShape);
    };
    let flattened = state.nested_budget.flatten(json_fields(fields)?)?;
    check_budget_amounts(&flattened)?;
    let document: Json =
        serde_json::from_value(serde_json::to_value(JsonData::Object(flattened.clone()))?)?;
    let data = OrganizationTableUpdate::from_value(&document)?;
    Ok((flattened, data))
}

// check_budget_amounts reads the flattened body before the typed model, so a 1e400 amount still reaches the 400
fn check_budget_amounts(fields: &BTreeMap<String, JsonData>) -> Result<(), LegacyError> {
    for field in AMOUNT_FIELDS {
        let Some(value) = fields.get(field) else {
            continue;
        };
        let shown = match value {
            JsonData::Number(number) => number.to_string(),
            JsonData::String(text) => text.clone(),
            JsonData::Null | JsonData::Bool(_) | JsonData::Array(_) | JsonData::Object(_) => {
                continue;
            }
        };
        let Ok(amount) = shown.parse::<f64>() else {
            continue;
        };
        if !amount.is_finite() || amount < 0.0_f64 {
            return Err(LegacyError::BudgetAmount {
                field,
                received: shown,
            });
        }
    }
    Ok(())
}

fn json_fields(fields: JsonObject) -> Result<BTreeMap<String, JsonData>, LegacyError> {
    let mut converted = BTreeMap::new();
    for (name, value) in fields {
        let data = to_json_data(&value).map_err(|error| LegacyError::Internal(Box::new(error)))?;
        converted.insert(name, data);
    }
    Ok(converted)
}

// model_dump(exclude_none=True), the merged metadata, the supplied grants and the actor, then jsonify_object
pub(super) fn update_fields(
    data: &OrganizationTableUpdate,
    stored_metadata: Option<&JsonData>,
    updated_by: String,
) -> Result<BTreeMap<String, JsonData>, LegacyError> {
    let text = serde_json::to_string(data)?;
    let mut payload: BTreeMap<String, JsonData> = serde_json::from_str(&text)?;
    payload.retain(|_name, value| !matches!(value, JsonData::Null));
    if let Some(metadata) = &data.metadata {
        let merged = merged_metadata(stored_metadata, metadata)?;
        payload.insert(METADATA_FIELD.to_owned(), merged);
    }
    if let Some(permission) = &data.object_permission {
        let fields = permission_fields(permission)
            .map_err(|error| LegacyError::Internal(Box::new(error)))?;
        payload.insert(PERMISSION_FIELD.to_owned(), JsonData::Object(fields));
    }
    payload.insert(UPDATED_BY_FIELD.to_owned(), JsonData::String(updated_by));
    Ok(jsonify_object(&payload, &SerdeJsonEncoder))
}

// B157's _update_dictionary over the stored metadata: stored JSON text is parsed back first
fn merged_metadata(
    stored: Option<&JsonData>,
    incoming: &BTreeMap<String, JsonData>,
) -> Result<JsonData, LegacyError> {
    let mut existing = stored_metadata(stored)?;
    let mut additions = JsonObject::new();
    for (name, value) in incoming {
        additions.insert(
            name.clone(),
            serde_json::from_value(serde_json::to_value(value)?)?,
        );
    }
    update_dictionary(&mut existing, &additions);
    to_json_data(&Json::Object(existing)).map_err(|error| LegacyError::Internal(Box::new(error)))
}

fn stored_metadata(stored: Option<&JsonData>) -> Result<JsonObject, LegacyError> {
    let Some(value) = stored else {
        return Ok(JsonObject::new());
    };
    match value {
        JsonData::Null => Ok(JsonObject::new()),
        JsonData::Object(fields) => {
            let mut converted = JsonObject::new();
            for (name, item) in fields {
                converted.insert(
                    name.clone(),
                    serde_json::from_value(serde_json::to_value(item)?)?,
                );
            }
            Ok(converted)
        }
        JsonData::String(text) => match serde_json::from_str::<Json>(text)? {
            Json::Null => Ok(JsonObject::new()),
            Json::Object(fields) => Ok(fields),
            Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_) => {
                Err(LegacyError::MetadataShape)
            }
        },
        JsonData::Bool(_) | JsonData::Number(_) | JsonData::Array(_) => {
            Err(LegacyError::MetadataShape)
        }
    }
}

async fn apply_permission(
    store: &PostgresStore,
    payload: &mut BTreeMap<String, JsonData>,
    existing_permission_id: Option<&str>,
) -> Result<(), LegacyError> {
    let availability = Availability::default();
    let prisma = PrismaClient {
        writer: store,
        reader: store,
        availability: &availability,
    };
    update_object_permission(payload, existing_permission_id, Some(prisma), &[]).await?;
    Ok(())
}

// B829's update_budget with the existing row's id: skipped when no settable field was sent or the id is empty
async fn apply_budget(
    state: &OrganizationUpdateState,
    flattened: &BTreeMap<String, JsonData>,
    budget_id: Option<&str>,
    principal: &Principal,
) -> Result<(), LegacyError> {
    let Some(linked_budget_id) = budget_id.filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    let mut request = BTreeMap::new();
    for field in BUDGET_SETTABLE_FIELDS {
        let Some(value) = flattened.get(field) else {
            continue;
        };
        // a non-null management field moved to metadata before the model, so it is not a budget field
        if !matches!(value, JsonData::Null) && MANAGEMENT_METADATA_FIELDS.contains(&field) {
            continue;
        }
        request.insert(field.to_owned(), value.clone());
    }
    if request.is_empty() {
        return Ok(());
    }
    request.insert(
        BUDGET_ID_FIELD.to_owned(),
        JsonData::String(linked_budget_id.to_owned()),
    );
    state.budget.update(principal, request).await
}
