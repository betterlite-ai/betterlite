use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use serde::Deserialize as _;
use serde::de::value::{Error as ValueError, StrDeserializer};
use serde::de::{DeserializeOwned, IntoDeserializer as _};

use super::error::BatchCreateRouteError;
use crate::api::batch_provider_create::{
    BatchOptionalParams, BatchProvider, BatchProviderCreateInput,
};

const MISSING_WINDOW: BatchCreateRouteError = BatchCreateRouteError::FieldMissing {
    name: "completion_window",
};
const MISSING_ENDPOINT: BatchCreateRouteError =
    BatchCreateRouteError::FieldMissing { name: "endpoint" };
const MISSING_FILE: BatchCreateRouteError = BatchCreateRouteError::FieldMissing {
    name: "input_file_id",
};

// litellm.acreate_batch's keywords, read by name out of the merged map; every other key stays behind
pub fn create_input(
    data: &JsonObject,
    provider: &str,
) -> Result<BatchProviderCreateInput, BatchCreateRouteError> {
    let named: StrDeserializer<'_, ValueError> = provider.into_deserializer();
    let custom_llm_provider = BatchProvider::deserialize(named).map_err(|_error| {
        BatchCreateRouteError::UnknownProvider {
            name: provider.to_owned(),
        }
    })?;
    Ok(BatchProviderCreateInput {
        completion_window: field(data, "completion_window")?.ok_or(MISSING_WINDOW)?,
        endpoint: field(data, "endpoint")?.ok_or(MISSING_ENDPOINT)?,
        input_file_id: field(data, "input_file_id")?.ok_or(MISSING_FILE)?,
        custom_llm_provider,
        metadata: field(data, "metadata")?,
        extra_headers: field(data, "extra_headers")?,
        extra_body: field(data, "extra_body")?,
        output_expires_after: field(data, "output_expires_after")?,
        model: field(data, "model")?,
        is_async: true,
        optional_params: optional_params(data)?,
    })
}

// GenericLiteLLMParams' fields create_batch reads from the same kwargs
fn optional_params(data: &JsonObject) -> Result<BatchOptionalParams, BatchCreateRouteError> {
    Ok(BatchOptionalParams {
        api_base: field(data, "api_base")?,
        api_key: field(data, "api_key")?,
        api_version: field(data, "api_version")?,
        organization: field(data, "organization")?,
        timeout: field(data, "timeout")?,
        request_timeout: field(data, "request_timeout")?,
        max_retries: field(data, "max_retries")?,
        vertex_project: field(data, "vertex_project")?,
        vertex_location: field(data, "vertex_location")?,
        vertex_credentials: field(data, "vertex_credentials")?,
        custom_endpoint: field(data, "custom_endpoint")?,
    })
}

// an absent or null keyword keeps its declared default
fn field<T>(data: &JsonObject, name: &'static str) -> Result<Option<T>, BatchCreateRouteError>
where
    T: DeserializeOwned,
{
    let value = match data.get(name) {
        None | Some(Json::Null) => return Ok(None),
        Some(value) => value,
    };
    serde_json::to_value(value)
        .and_then(serde_json::from_value)
        .map(Some)
        .map_err(|_error| BatchCreateRouteError::FieldType { name })
}
