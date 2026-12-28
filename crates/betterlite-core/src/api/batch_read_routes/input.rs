use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::api::batch_provider_read::BatchProviderReadInput;
use crate::api::batch_route_support::tags::{MetadataError, litellm_metadata_of};

// aretrieve_batch's own keywords; every other key of the merged map stays behind
const KEYWORDS: [&str; 4] = ["batch_id", "extra_headers", "extra_body", "model"];

// the GenericLiteLLMParams fields retrieve_batch reads from the same kwargs
const PARAMS: [&str; 30] = [
    "api_base",
    "api_key",
    "api_version",
    "organization",
    "max_retries",
    "timeout",
    "request_timeout",
    "vertex_project",
    "vertex_location",
    "vertex_credentials",
    "azure_ad_token",
    "tenant_id",
    "client_id",
    "client_secret",
    "azure_scope",
    "azure_username",
    "azure_password",
    "aws_region_name",
    "aws_access_key_id",
    "aws_secret_access_key",
    "aws_session_token",
    "aws_session_name",
    "aws_profile_name",
    "aws_role_name",
    "aws_web_identity_token",
    "aws_sts_endpoint",
    "aws_external_id",
    "aws_session_tags",
    "aws_bedrock_runtime_endpoint",
    "aws_bedrock_project_id",
];

// aretrieve_batch(custom_llm_provider=provider, **data): its keywords and params are taken by name, never the whole map
pub fn read_input(
    data: &JsonObject,
    provider: &str,
) -> Result<BatchProviderReadInput, serde_json::Error> {
    let mut input = picked(data, &KEYWORDS);
    input.insert("provider".to_owned(), Json::Text(provider.to_owned()));
    input.insert("aretrieve_batch".to_owned(), Json::Bool(true));
    input.insert(
        "optional_params".to_owned(),
        Json::Object(picked(data, &PARAMS)),
    );
    // a value pass keeps the untagged timeout readable whatever number shape it holds
    serde_json::to_value(&input).and_then(serde_json::from_value)
}

// the named keys of the merged map, each as the kwargs hold it
pub(crate) fn picked(data: &JsonObject, names: &[&str]) -> JsonObject {
    names
        .iter()
        .filter_map(|name| Some(((*name).to_owned(), data.get(*name)?.clone())))
        .collect()
}

// prepare_data_with_credentials wrote file_id; data["batch_id"] = data.pop("file_id", original_batch_id) moves it back
pub fn batch_id_from_file_id(data: &mut JsonObject, original_batch_id: &str) {
    let batch_id = data
        .shift_remove("file_id")
        .unwrap_or_else(|| Json::Text(original_batch_id.to_owned()));
    data.insert("batch_id".to_owned(), batch_id);
}

// the read moves file_id to batch_id, names the model and keeps any model_group
pub fn model_read_data(
    data: &mut JsonObject,
    original_batch_id: &str,
    model: &str,
) -> Result<(), MetadataError> {
    batch_id_from_file_id(data, original_batch_id);
    // provider-config providers such as bedrock need model in the kwargs to load their batches config
    data.insert("model".to_owned(), Json::Text(model.to_owned()));
    litellm_metadata_of(data)?
        .entry("model_group".to_owned())
        .or_insert_with(|| Json::Text(model.to_owned()));
    Ok(())
}
