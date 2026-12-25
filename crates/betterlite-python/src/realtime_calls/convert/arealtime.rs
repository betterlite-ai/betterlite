use betterlite_core::api::realtime_backend_transport::protocol::client_wants_beta;
use betterlite_core::api::realtime_connect::RealtimeConnectParams;
use betterlite_core::api::realtime_connect::declared::{declared, declared_params};
use betterlite_core::api::realtime_contracts::transport::WebSocketScope;
use betterlite_core::api::realtime_http_calls::logging::params;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;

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
    let mut params = declared_params(&mut extra, RealtimeConnectParams::default())
        .map_err(|error| ConvertError::Declared { key: error.key })?;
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
        query_params: declared::<IndexMap<String, String>>(&mut extra, "query_params")
            .map_err(|error| ConvertError::Declared { key: error.key })?,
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
