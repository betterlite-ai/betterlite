use uuid::Uuid;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::model_team_assignment::json::{text_field, without_nulls};
use crate::model_team_assignment::types::{MIRRORED_PRICING_FIELDS, StoredDeployment};

use super::error::{PatchFailure, unexpected};
use super::store::StoredRow;

// create_object_audit_log's before_value and after_value: db_model.model_dump_json(exclude_none=True) and the same
// dump of the row the update returned.
pub fn values(existing: &StoredRow, written: &StoredRow) -> Result<(String, String), PatchFailure> {
    let before = encode(deployment_dump(&existing.dump, &existing.deployment))?;
    let after = encode(without_nulls(&written.dump))?;
    Ok((before, after))
}

// Deployment(**row.model_dump(exclude_none=True)): the row's columns with the two blobs pydantic would rebuild, nulls
// gone, each price mirrored onto ModelInfo, and ModelInfo's own defaults filled in.
fn deployment_dump(row: &JsonObject, deployment: &StoredDeployment) -> JsonObject {
    let mut value = without_nulls(row);
    value.insert(
        "litellm_params".to_owned(),
        Json::Object(without_nulls(&deployment.litellm_params)),
    );
    value.insert(
        "model_info".to_owned(),
        Json::Object(model_info(
            &deployment.litellm_params,
            &deployment.model_info,
        )),
    );
    value
}

// ModelInfo(**stored) after Deployment.__init__ mirrored the non-null prices and filled its defaults.
fn model_info(params: &JsonObject, info: &JsonObject) -> JsonObject {
    let mut built = without_nulls(info);
    let id = text_field(&built, "id").map_or_else(|| Uuid::new_v4().to_string(), str::to_owned);
    built.insert("id".to_owned(), Json::Text(id));
    for flag in ["db_model", "member_auto_router"] {
        built.entry(flag.to_owned()).or_insert(Json::Bool(false));
    }
    for field in MIRRORED_PRICING_FIELDS {
        if let Some(price) = params
            .get(field)
            .filter(|price| !matches!(price, Json::Null))
        {
            built.insert(field.to_owned(), price.clone());
        }
    }
    built
}

fn encode(value: JsonObject) -> Result<String, PatchFailure> {
    serde_json::to_string(&Json::Object(value)).map_err(|error| unexpected(&error))
}
