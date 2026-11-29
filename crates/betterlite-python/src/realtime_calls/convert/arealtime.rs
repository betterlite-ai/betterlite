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
    Ok(ConnectArguments {
        model,
        params: RealtimeConnectParams {
            api_base: arguments.api_base,
            api_key: arguments.api_key,
            api_version: arguments.api_version,
            azure_ad_token: declared::<SecretString>(&mut extra, "azure_ad_token")?,
            timeout: arguments.timeout,
            generic_api_base: declared(&mut extra, "generic_api_base")?,
            generic_api_version: declared(&mut extra, "generic_api_version")?,
            generic_realtime_protocol: declared(&mut extra, "generic_realtime_protocol")?,
            headers: declared::<HeaderMap>(&mut extra, "headers")?,
            extra_headers: declared::<HeaderMap>(&mut extra, "extra_headers")?,
            user: declared(&mut extra, "user")?,
            metadata: declared(&mut extra, "metadata")?,
            litellm_metadata: declared(&mut extra, "litellm_metadata")?,
            guardrails: declared(&mut extra, "guardrails")?,
            user_api_key_dict: declared(&mut extra, "user_api_key_dict")?,
            realtime_protocol: declared(&mut extra, "realtime_protocol")?,
            vertex_credentials: declared(&mut extra, "vertex_credentials")?,
            vertex_ai_credentials: declared(&mut extra, "vertex_ai_credentials")?,
            vertex_project: declared(&mut extra, "vertex_project")?,
            vertex_ai_project: declared(&mut extra, "vertex_ai_project")?,
            vertex_location: declared(&mut extra, "vertex_location")?,
            vertex_ai_location: declared(&mut extra, "vertex_ai_location")?,
            aws_region_name: declared(&mut extra, "aws_region_name")?,
            aws_access_key_id: declared::<SecretString>(&mut extra, "aws_access_key_id")?,
            aws_secret_access_key: declared::<SecretString>(&mut extra, "aws_secret_access_key")?,
            aws_session_token: declared::<SecretString>(&mut extra, "aws_session_token")?,
            aws_role_name: declared(&mut extra, "aws_role_name")?,
            aws_session_name: declared(&mut extra, "aws_session_name")?,
            aws_profile_name: declared(&mut extra, "aws_profile_name")?,
            aws_web_identity_token: declared::<SecretString>(&mut extra, "aws_web_identity_token")?,
            aws_sts_endpoint: declared(&mut extra, "aws_sts_endpoint")?,
            aws_bedrock_runtime_endpoint: declared(&mut extra, "aws_bedrock_runtime_endpoint")?,
            aws_external_id: declared(&mut extra, "aws_external_id")?,
            aws_session_tags: declared(&mut extra, "aws_session_tags")?,
            tenant_id: declared(&mut extra, "tenant_id")?,
            client_id: declared(&mut extra, "client_id")?,
            client_secret: declared::<SecretString>(&mut extra, "client_secret")?,
            azure_username: declared(&mut extra, "azure_username")?,
            azure_password: declared::<SecretString>(&mut extra, "azure_password")?,
            azure_scope: declared(&mut extra, "azure_scope")?,
        },
        query_params: declared::<IndexMap<String, String>>(&mut extra, "query_params")?,
        client_sent_beta: client_wants_beta(scope),
        litellm_params,
    })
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
