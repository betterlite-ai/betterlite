use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::de::DeserializeOwned;
use thiserror::Error;

use super::RealtimeConnectParams;

// GenericLiteLLMParams refuses a declared kwarg of another type, and the error names that kwarg
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("the realtime call's {key} argument is not of its declared type")]
pub struct DeclaredError {
    pub key: &'static str,
}

// the kwargs GenericLiteLLMParams declares, in the order RealtimeConnectParams lists them; the SDK call and the proxy route both hand theirs here
pub fn declared_params(
    extra: &mut IndexMap<String, Json>,
    mut params: RealtimeConnectParams,
) -> Result<RealtimeConnectParams, DeclaredError> {
    params.azure_ad_token = declared::<SecretString>(extra, "azure_ad_token")?;
    params.generic_api_base = declared(extra, "generic_api_base")?;
    params.generic_api_version = declared(extra, "generic_api_version")?;
    params.generic_realtime_protocol = declared(extra, "generic_realtime_protocol")?;
    params.headers = declared(extra, "headers")?;
    params.user = declared(extra, "user")?;
    params.metadata = declared(extra, "metadata")?;
    params.litellm_metadata = declared(extra, "litellm_metadata")?;
    params.guardrails = declared(extra, "guardrails")?;
    params.user_api_key_dict = declared(extra, "user_api_key_dict")?;
    params.realtime_protocol = declared(extra, "realtime_protocol")?;
    params.vertex_credentials = declared(extra, "vertex_credentials")?;
    params.vertex_ai_credentials = declared(extra, "vertex_ai_credentials")?;
    params.vertex_project = declared(extra, "vertex_project")?;
    params.vertex_ai_project = declared(extra, "vertex_ai_project")?;
    params.vertex_location = declared(extra, "vertex_location")?;
    params.vertex_ai_location = declared(extra, "vertex_ai_location")?;
    params.aws_region_name = declared(extra, "aws_region_name")?;
    params.aws_access_key_id = declared::<SecretString>(extra, "aws_access_key_id")?;
    params.aws_secret_access_key = declared::<SecretString>(extra, "aws_secret_access_key")?;
    params.aws_session_token = declared::<SecretString>(extra, "aws_session_token")?;
    params.aws_role_name = declared(extra, "aws_role_name")?;
    params.aws_session_name = declared(extra, "aws_session_name")?;
    params.aws_profile_name = declared(extra, "aws_profile_name")?;
    params.aws_web_identity_token = declared::<SecretString>(extra, "aws_web_identity_token")?;
    params.aws_sts_endpoint = declared(extra, "aws_sts_endpoint")?;
    params.aws_bedrock_runtime_endpoint = declared(extra, "aws_bedrock_runtime_endpoint")?;
    params.aws_external_id = declared(extra, "aws_external_id")?;
    params.aws_session_tags = declared(extra, "aws_session_tags")?;
    params.tenant_id = declared(extra, "tenant_id")?;
    params.client_id = declared(extra, "client_id")?;
    params.client_secret = declared::<SecretString>(extra, "client_secret")?;
    params.azure_username = declared(extra, "azure_username")?;
    params.azure_password = declared::<SecretString>(extra, "azure_password")?;
    params.azure_scope = declared(extra, "azure_scope")?;
    Ok(params)
}

// GenericLiteLLMParams takes one declared kwarg and answers None when it is absent or null; from_value keeps a float under arbitrary_precision
pub fn declared<T>(
    extra: &mut IndexMap<String, Json>,
    key: &'static str,
) -> Result<Option<T>, DeclaredError>
where
    T: DeserializeOwned,
{
    let Some(value) = extra.shift_remove(key) else {
        return Ok(None);
    };
    let document = serde_json::to_value(&value).map_err(|_error| DeclaredError { key })?;
    serde_json::from_value::<Option<T>>(document).map_err(|_error| DeclaredError { key })
}
