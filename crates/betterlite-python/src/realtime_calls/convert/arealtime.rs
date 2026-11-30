use betterlite_core::api::realtime_backend_transport::protocol::client_wants_beta;
use betterlite_core::api::realtime_connect::RealtimeConnectParams;
use betterlite_core::api::realtime_contracts::error::HeaderMap;
use betterlite_core::api::realtime_contracts::transport::WebSocketScope;
use betterlite_core::api::realtime_http_calls::logging::params;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use secrecy::SecretString;
use serde::de::DeserializeOwned;

use super::{Arguments, ConvertError};

// _arealtime's named arguments and kwargs, ready for B1011's connect call
pub(crate) struct ConnectArguments {
    pub(crate) model: String,
    pub(crate) params: RealtimeConnectParams,
    pub(crate) query_params: Option<IndexMap<String, String>>,
    pub(crate) client_sent_beta: bool,
    pub(crate) litellm_params: IndexMap<String, Json>,
}

// LiteLLM hands the kwargs to GenericLiteLLMParams, which reads the keys it declares and drops the rest, so an unknown key never reaches the params
pub(crate) fn connect(
    arguments: Arguments,
    scope: &WebSocketScope,
) -> Result<ConnectArguments, ConvertError> {
    let Some(model) = arguments.model else {
        return Err(ConvertError::Missing("model"));
    };
    let mut extra = arguments.extra;
    let litellm_params = litellm_params(arguments.api_base.as_deref());
    let mut params = declared_params(&mut extra, RealtimeConnectParams::default())?;
    params.api_base = arguments.api_base;
    params.api_key = arguments.api_key;
    params.api_version = arguments.api_version;
    params.timeout = arguments.timeout;
    // the payload carries extra_headers as its own argument, and GenericLiteLLMParams reads it from kwargs
    params.extra_headers = arguments.extra_headers.map(|headers| {
        headers
            .into_iter()
            .map(|(name, value)| (name, Json::Text(value)))
            .collect()
    });
    Ok(ConnectArguments {
        model,
        params,
        query_params: declared::<IndexMap<String, String>>(&mut extra, "query_params")?,
        client_sent_beta: client_wants_beta(scope),
        litellm_params,
    })
}

// the kwargs GenericLiteLLMParams declares, in the order RealtimeConnectParams lists them
fn declared_params(
    extra: &mut IndexMap<String, Json>,
    mut params: RealtimeConnectParams,
) -> Result<RealtimeConnectParams, ConvertError> {
    params.azure_ad_token = declared::<SecretString>(extra, "azure_ad_token")?;
    params.generic_api_base = declared(extra, "generic_api_base")?;
    params.generic_api_version = declared(extra, "generic_api_version")?;
    params.generic_realtime_protocol = declared(extra, "generic_realtime_protocol")?;
    params.headers = declared::<HeaderMap>(extra, "headers")?;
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

// get_litellm_params answers api_base as a named argument and every declared kwarg, so the log carries it and nothing else
fn litellm_params(api_base: Option<&str>) -> IndexMap<String, Json> {
    params([(
        "api_base",
        api_base.map_or(Json::Null, |base| Json::Text(base.to_owned())),
    )])
}

// GenericLiteLLMParams takes one declared kwarg, answers None when it is absent or null, and refuses a value of another type
fn declared<T>(
    extra: &mut IndexMap<String, Json>,
    key: &'static str,
) -> Result<Option<T>, ConvertError>
where
    T: DeserializeOwned,
{
    let Some(value) = extra.shift_remove(key) else {
        return Ok(None);
    };
    let text = serde_json::to_string(&value).map_err(|_error| ConvertError::Declared { key })?;
    serde_json::from_str::<Option<T>>(&text).map_err(|_error| ConvertError::Declared { key })
}
