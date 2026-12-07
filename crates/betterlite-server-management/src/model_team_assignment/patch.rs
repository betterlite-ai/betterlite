use std::convert::Infallible;

use betterlite_db::budget_permission_rows::Timestamp;
use betterlite_db::model_secrets::ModelSecretsError;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::request_pricing::fields::{
    echoed_cost_map_fields, echoed_cost_map_pricing_fields, same_value,
    without_server_derived_pricing,
};
use betterlite_secrets::secret_codec::StoredValue;
use secrecy::{ExposeSecret as _, SecretString};

use chrono::{DateTime, NaiveDate, NaiveDateTime, NaiveTime};

use super::catalog::LiveCostMap as _;
use super::error::ModelTeamAssignmentError;
use super::json::without_nulls;
use super::types::{
    MIRRORED_PRICING_FIELDS, PatchSources, PreparedUpdate, StoredDeployment, UpdateDeployment,
};
use crate::jobs::ptu::attribution::PtuAttribution;
use crate::model_effective_fields::{
    effective::effective_complexity_config,
    ptu::{check_ptu_fields_allowed, check_ptu_model_info, explicitly_cleared_ptu_fields},
};
use crate::model_ptu_pricing::DeploymentBlobs;
use crate::model_ptu_pricing::catalog::loaded_catalog_entry;
use crate::model_ptu_pricing::delta::{PtuPatch, ptu_pricing_delta};
use crate::model_ptu_pricing::zeroed::write_ptu_pricing;
use crate::scim_projections::timestamps::isoformat;

const COMPLEXITY_ROUTER_CONFIG: &str = "complexity_router_config";

// The ModelInfo fields pydantic parses as datetime, which update_db_model re-serializes with isoformat.
const DATETIME_FIELDS: [&str; 4] = [
    "created_at",
    "updated_at",
    "ptu_effective_from",
    "ptu_effective_to",
];

const AWARE_FORMATS: [&str; 2] = ["%Y-%m-%dT%H:%M:%S%.f%:z", "%Y-%m-%d %H:%M:%S%.f%:z"];
const NAIVE_FORMATS: [&str; 4] = [
    "%Y-%m-%dT%H:%M:%S%.f",
    "%Y-%m-%dT%H:%M:%S",
    "%Y-%m-%d %H:%M:%S%.f",
    "%Y-%m-%d %H:%M:%S",
];

// CLEARABLE_LITELLM_PARAMS: a null stops the capability slot or credential from being used
const CLEARABLE_PARAMS: [&str; 2] = ["cache_control_injection_points", "litellm_credential_name"];

// the two compression switches are not mirrored, so a null clears the params blob only
const COMPRESSION_PARAMS: [&str; 2] = [
    "auto_router_model_compression",
    "auto_router_routing_compression",
];

struct MergedBlobs {
    model_name: String,
    litellm_params: JsonObject,
    model_info: JsonObject,
}

impl MergedBlobs {
    fn new(db_model: &StoredDeployment, patch: &UpdateDeployment) -> Self {
        let model_name = match patch.model_name.as_deref() {
            Some(name) if !name.is_empty() => name.to_owned(),
            Some(_) | None => db_model.model_name.clone(),
        };
        let stored_info = without_nulls(&db_model.model_info);
        let echoed = echoed_cost_map_pricing_fields(&stored_info);
        let model_info = stored_info
            .into_iter()
            .filter(|(field, _value)| !echoed.contains(field))
            .collect();
        Self {
            model_name,
            litellm_params: without_nulls(&db_model.litellm_params),
            model_info,
        }
    }
}

// update_db_model: merged_model_name or the stored one, then both blobs merged around the patch, then the clears.
pub async fn update_db_model(
    db_model: &StoredDeployment,
    patch: &UpdateDeployment,
    sources: &PatchSources<'_>,
) -> Result<PreparedUpdate, ModelTeamAssignmentError> {
    if let Some(info) = &patch.model_info {
        check_ptu_fields_allowed(info, sources.attribution).await?;
    }
    let mut merged = MergedBlobs::new(db_model, patch);
    if let Some(params) = &patch.litellm_params {
        merge_params(
            &mut merged,
            params,
            &db_model.litellm_params,
            sources.cipher,
        )?;
    }
    if let Some(info) = &patch.model_info {
        merge_model_info(&mut merged, db_model, info, sources).await;
    }
    clear_param_nulls(&mut merged, patch);
    clear_model_info_nulls(&mut merged, patch, sources.attribution).await;
    check_ptu_model_info(&merged.model_info)?;
    apply_ptu_pricing(&mut merged, db_model, patch, sources.attribution).await?;
    normalize_datetimes(&mut merged.model_info);
    prepare(patch, merged)
}

// encrypt_value_helper on every non-null value: only strings are sealed, and a jev complexity config keeps the stored transport
fn merge_params(
    merged: &mut MergedBlobs,
    patch: &JsonObject,
    stored: &JsonObject,
    cipher: &DbCipher,
) -> Result<(), ModelTeamAssignmentError> {
    for (field, value) in patch {
        if matches!(value, Json::Null) {
            continue;
        }
        let merged_value = if field == COMPLEXITY_ROUTER_CONFIG {
            effective_complexity_config(Some(patch), Some(stored)).unwrap_or_else(|| value.clone())
        } else {
            sealed_value(field, value, cipher)?
        };
        merged.litellm_params.insert(field.clone(), merged_value);
    }
    Ok(())
}

fn sealed_value(
    field: &str,
    value: &Json,
    cipher: &DbCipher,
) -> Result<Json, ModelTeamAssignmentError> {
    let Json::Text(text) = value else {
        return Ok(value.clone());
    };
    let stored = StoredValue::<Infallible>::Text(SecretString::from(text.clone()));
    let sealed =
        cipher
            .encrypt_value(stored, None)
            .map_err(|source| ModelSecretsError::Encryption {
                key: field.to_owned(),
                source,
            })?;
    match sealed {
        StoredValue::Text(ciphertext) => Ok(Json::Text(ciphertext.expose_secret().to_owned())),
        StoredValue::Other(never) => match never {},
    }
}

// the incoming blob minus cost-map echoes, then every echoed field whose stored value differs is dropped so the live map wins
async fn merge_model_info(
    merged: &mut MergedBlobs,
    db_model: &StoredDeployment,
    incoming: &JsonObject,
    sources: &PatchSources<'_>,
) {
    let supplied = without_nulls(incoming);
    let live = sources
        .live
        .cost_entry(sources.cipher, &db_model.litellm_params, &supplied)
        .await;
    let loaded = loaded_catalog_entry(&supplied, sources.loaded);
    let echoed = echoed_cost_map_fields(&supplied, &[&live, &loaded]);
    for (field, value) in without_server_derived_pricing(&supplied) {
        if !echoed.contains(&field) {
            merged.model_info.insert(field, value);
        }
    }
    for field in echoed {
        let differs = match (merged.model_info.get(&field), supplied.get(&field)) {
            (Some(stored), Some(submitted)) => !same_value(stored, submitted),
            (Some(_), None) | (None, _) => false,
        };
        if differs {
            merged.model_info.shift_remove(&field);
        }
    }
}

// model_fields_set nulls: the mirrored prices and the two clearable params leave both blobs, the compression switches one
fn clear_param_nulls(merged: &mut MergedBlobs, patch: &UpdateDeployment) {
    let Some(params) = &patch.litellm_params else {
        return;
    };
    for field in params.keys() {
        if !matches!(params.get(field), Some(Json::Null)) {
            continue;
        }
        let clears_both = MIRRORED_PRICING_FIELDS.contains(&field.as_str())
            || CLEARABLE_PARAMS.contains(&field.as_str());
        if clears_both || COMPRESSION_PARAMS.contains(&field.as_str()) {
            merged.litellm_params.shift_remove(field);
        }
        if clears_both {
            merged.model_info.shift_remove(field);
        }
    }
}

async fn clear_model_info_nulls(
    merged: &mut MergedBlobs,
    patch: &UpdateDeployment,
    attribution: &dyn PtuAttribution,
) {
    let Some(info) = &patch.model_info else {
        return;
    };
    for field in info.keys() {
        if matches!(info.get(field), Some(Json::Null))
            && MIRRORED_PRICING_FIELDS.contains(&field.as_str())
        {
            merged.model_info.shift_remove(field);
            merged.litellm_params.shift_remove(field);
        }
    }
    for field in explicitly_cleared_ptu_fields(Some(info), attribution).await {
        merged.model_info.shift_remove(field);
    }
}

async fn apply_ptu_pricing(
    merged: &mut MergedBlobs,
    db_model: &StoredDeployment,
    patch: &UpdateDeployment,
    attribution: &dyn PtuAttribution,
) -> Result<(), ModelTeamAssignmentError> {
    let stored_info = without_nulls(&db_model.model_info);
    let blobs = DeploymentBlobs {
        model_info: &merged.model_info,
        litellm_params: &merged.litellm_params,
    };
    let ptu_patch = PtuPatch {
        litellm_params: patch.litellm_params.as_ref(),
        model_info: patch.model_info.as_ref(),
    };
    let delta = ptu_pricing_delta(&stored_info, blobs, ptu_patch, attribution).await?;
    write_ptu_pricing(&delta.written, &mut merged.model_info)?;
    write_ptu_pricing(&delta.written, &mut merged.litellm_params)?;
    for field in delta.released {
        merged.model_info.shift_remove(field);
        merged.litellm_params.shift_remove(field);
    }
    Ok(())
}

fn normalize_datetimes(model_info: &mut JsonObject) {
    for field in DATETIME_FIELDS {
        let Some(Json::Text(text)) = model_info.get(field) else {
            continue;
        };
        if let Some(iso) = isoformat_datetime(text) {
            model_info.insert(field.to_owned(), Json::Text(iso));
        }
    }
}

// The isoformat text pydantic would store for a datetime it parsed from this string; None when it is not one.
fn isoformat_datetime(text: &str) -> Option<String> {
    if let Ok(aware) = DateTime::parse_from_rfc3339(text) {
        return Some(isoformat(Timestamp::Aware(aware)));
    }
    for format in AWARE_FORMATS {
        if let Ok(aware) = DateTime::parse_from_str(text, format) {
            return Some(isoformat(Timestamp::Aware(aware)));
        }
    }
    for format in NAIVE_FORMATS {
        if let Ok(naive) = NaiveDateTime::parse_from_str(text, format) {
            return Some(isoformat(Timestamp::Naive(naive)));
        }
    }
    let date = NaiveDate::parse_from_str(text, "%Y-%m-%d").ok()?;
    Some(isoformat(Timestamp::Naive(date.and_time(NaiveTime::MIN))))
}

fn prepare(
    patch: &UpdateDeployment,
    merged: MergedBlobs,
) -> Result<PreparedUpdate, ModelTeamAssignmentError> {
    let encode = |source: serde_json::Error| ModelTeamAssignmentError::Row { source };
    let litellm_params = serde_json::to_string(&merged.litellm_params).map_err(encode)?;
    let model_info = serde_json::to_string(&merged.model_info).map_err(encode)?;
    Ok(PreparedUpdate {
        model_name: merged.model_name,
        litellm_params,
        model_info,
        blocked: patch.blocked,
    })
}
