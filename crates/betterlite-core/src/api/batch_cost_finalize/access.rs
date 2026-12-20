use std::error::Error;
use std::future::Future;

use betterlite_models::model_registration::JsonObject;

use crate::api::batch_managed_records::MANAGED_FILE_ID_PREFIX;
use crate::api::file_routing_ids::routing::get_original_file_id;
use crate::api::managed_resource_ids::is_base64_encoded_unified_id;

// _extract_file_access_credentials' list, in LiteLLM's own order: the auth and client settings a provider file read needs
const CREDENTIAL_KEYS: [&str; 29] = [
    "api_key",
    "api_base",
    "api_version",
    "organization",
    "azure_ad_token",
    "azure_ad_token_provider",
    "vertex_project",
    "vertex_location",
    "vertex_credentials",
    "gcs_bucket_name",
    "bucket_name",
    "s3_endpoint_url",
    "s3_region_name",
    "timeout",
    "max_retries",
    "_litellm_internal_model_credentials",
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

// the marked field a unified file id embeds the provider's own output file id under
const OUTPUT_FILE_FIELD: &str = "llm_output_file_id,";

// one afile_content call: the provider's file id, the provider, and the credentials the router resolved for the file
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileContentCall {
    pub file_id: String,
    pub custom_llm_provider: String,
    pub credentials: JsonObject,
}

// afile_content, answered by whichever file content source the server injects
pub trait ManagedFileContent: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn content(
        &self,
        call: &FileContentCall,
    ) -> impl Future<Output = Result<Vec<u8>, Self::Error>> + Send;
}

// _provider_output_file_id: a unified id yields its embedded output file id, a model-encoded id its original id, any other id itself
#[must_use]
pub fn provider_output_file_id(output_file_id: &str) -> String {
    let Some(unified_file_id) =
        is_base64_encoded_unified_id(output_file_id, MANAGED_FILE_ID_PREFIX)
    else {
        return get_original_file_id(output_file_id);
    };
    let Some((_, rest)) = unified_file_id.split_once(OUTPUT_FILE_FIELD) else {
        tracing::error!(
            file_id = output_file_id,
            "Failed to extract LLM output file ID from unified file ID"
        );
        return output_file_id.to_owned();
    };
    let extracted = rest.split_once(';').map_or(rest, |(value, _)| value);
    tracing::debug!("Extracted LLM output file ID from unified file ID: {extracted}");
    extracted.to_owned()
}

// _extract_file_access_credentials: only the file-access keys of litellm_params reach afile_content, everything else stays behind
#[must_use]
pub fn file_access_credentials(litellm_params: &JsonObject) -> JsonObject {
    let mut credentials = JsonObject::new();
    for name in CREDENTIAL_KEYS {
        if let Some(value) = litellm_params.get(name) {
            credentials.insert(name.to_owned(), value.clone());
        }
    }
    credentials
}
