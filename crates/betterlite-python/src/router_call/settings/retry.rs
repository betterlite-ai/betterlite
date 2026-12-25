use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::retry_policy::policy::RetryPolicy;
use serde_json::Deserializer;

use super::super::convert::{ConvertError, OBJECT};
use super::parse::present;

pub(super) fn retry_policy(fields: &JsonObject) -> Result<Option<RetryPolicy>, ConvertError> {
    let Some(value) = present(fields, "retry_policy") else {
        return Ok(None);
    };
    let Json::Object(raw) = value else {
        return Err(ConvertError::Field {
            field: "retry_policy",
            expected: OBJECT,
        });
    };
    let bytes = serde_json::to_vec(raw).map_err(|source| ConvertError::Encode { source })?;
    let mut decoder = Deserializer::from_slice(&bytes);
    let policy = serde_path_to_error::deserialize(&mut decoder)?;
    Ok(Some(policy))
}
