use betterlite_db::model_secrets::prepare_encrypted_model;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::request_pricing::custom_fields::CUSTOM_PRICING_FIELDS;

use super::error::Failure;
use crate::model_effective_fields::effective::effective_complexity_config;
use crate::model_patch::request::PatchRequest;
use crate::model_team_assignment::json::{text_field, without_nulls};
use crate::model_team_assignment::types::{PreparedUpdate, StoredDeployment};

// The legacy update iterates updateLiteLLMParams.dict(), so omitted provider extras fall out while declared fields survive.
const DECLARED: &[&str] = &[
    "api_key",
    "api_base",
    "api_version",
    "azure_ad_token",
    "tenant_id",
    "client_id",
    "client_secret",
    "azure_scope",
    "azure_username",
    "azure_password",
    "vertex_project",
    "vertex_location",
    "vertex_credentials",
    "region_name",
    "gcs_bucket_name",
    "bucket_name",
    "aws_access_key_id",
    "aws_secret_access_key",
    "aws_session_token",
    "aws_region_name",
    "aws_session_name",
    "aws_profile_name",
    "aws_role_name",
    "aws_web_identity_token",
    "aws_sts_endpoint",
    "aws_external_id",
    "aws_session_tags",
    "aws_bedrock_runtime_endpoint",
    "aws_bedrock_project_id",
    "s3_bucket_name",
    "s3_endpoint_url",
    "s3_region_name",
    "s3_access_key_id",
    "s3_secret_access_key",
    "s3_encryption_key_id",
    "s3_bucket_owner",
    "aws_batch_role_arn",
    "s3_output_bucket_name",
    "bedrock_tags",
    "watsonx_region_name",
    "custom_llm_provider",
    "tpm",
    "rpm",
    "itpm",
    "otpm",
    "timeout",
    "stream_timeout",
    "max_retries",
    "drop_params",
    "organization",
    "configurable_clientside_auth_params",
    "litellm_credential_name",
    "provider_affinity_header",
    "litellm_trace_id",
    "max_file_size_mb",
    "default_api_key_tpm_limit",
    "default_api_key_rpm_limit",
    "max_budget",
    "budget_duration",
    "keepalive_seconds",
    "allow_client_keepalive_override",
    "use_in_pass_through",
    "use_litellm_proxy",
    "use_chat_completions_api",
    "use_xai_oauth",
    "merge_reasoning_content_in_choices",
    "model_info",
    "mock_response",
    "tags",
    "tag_regex",
    "auto_router_config_path",
    "auto_router_config",
    "auto_router_default_model",
    "auto_router_embedding_model",
    "auto_router_max_input_chars",
    "auto_router_routing_compression",
    "auto_router_model_compression",
    "complexity_router_config",
    "complexity_router_default_model",
    "adaptive_router_default_model",
    "adaptive_router_config",
    "quality_router_config",
    "quality_router_default_model",
    "vector_store_id",
    "milvus_text_field",
    "milvus_db_name",
    "milvus_partition_names",
    "valkey_host",
    "valkey_port",
    "valkey_password",
    "valkey_ssl",
    "valkey_text_field",
    "valkey_embedding_field",
    "model",
    // The request schema declares these alongside the fields in CUSTOM_PRICING_FIELDS.
    "tiered_pricing",
    "output_vector_size",
    "regional_processing_uplift_multiplier_eu",
    "regional_processing_uplift_multiplier_us",
    "regional_endpoint_uplift_multiplier",
];

pub(super) fn prepare(
    request: &PatchRequest,
    stored: &StoredDeployment,
    cipher: &DbCipher,
    marker: Option<bool>,
) -> Result<PreparedUpdate, Failure> {
    let patch = &request.patch;
    let params = patch.litellm_params.as_ref().ok_or(Failure::Params)?;
    let mut info = without_nulls(&stored.model_info);
    if let Some(flag) = marker {
        info.entry("id".to_owned())
            .or_insert_with(|| Json::Text(stored.model_id.clone()));
        info.entry("db_model".to_owned())
            .or_insert(Json::Bool(false));
        info.insert("member_auto_router".to_owned(), Json::Bool(flag));
    }
    let rename = patch
        .model_name
        .as_ref()
        .filter(|_| text_field(&info, "team_id").is_none());
    Ok(PreparedUpdate {
        model_name: rename.unwrap_or(&stored.model_name).clone(),
        litellm_params: merged(params, stored, cipher)?,
        model_info: serde_json::to_string(&info)?,
        blocked: None,
    })
}

fn merged(
    incoming: &JsonObject,
    stored: &StoredDeployment,
    cipher: &DbCipher,
) -> Result<String, Failure> {
    let mut deployment = JsonObject::new();
    deployment.insert(
        "model_name".to_owned(),
        Json::Text(stored.model_name.clone()),
    );
    let mut identity = JsonObject::new();
    identity.insert("id".to_owned(), Json::Text(stored.model_id.clone()));
    deployment.insert("model_info".to_owned(), Json::Object(identity));
    deployment.insert("litellm_params".to_owned(), Json::Object(incoming.clone()));
    let sealed = prepare_encrypted_model(&deployment, cipher, None, None)?;
    let mut updated: JsonObject = serde_json::from_str(&sealed.litellm_params)?;
    for (name, value) in &stored.litellm_params {
        let keep = incoming.contains_key(name)
            || DECLARED.contains(&name.as_str())
            || CUSTOM_PRICING_FIELDS.contains(&name.as_str());
        if keep && !matches!(value, Json::Null) {
            updated.entry(name.clone()).or_insert_with(|| value.clone());
        }
    }
    if let Some(config) = effective_complexity_config(Some(incoming), Some(&stored.litellm_params))
    {
        updated.insert("complexity_router_config".to_owned(), config);
    }
    Ok(serde_json::to_string(&updated)?)
}
