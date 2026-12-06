use std::collections::BTreeMap;
use std::str::FromStr;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_auth::route_match::canonical::RequestRouteSource;
use betterlite_config::sections::Section;
use betterlite_config::sections::passthrough_websocket::Raw as WebsocketRaw;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::error::OrHelperError as _;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server_passthrough::passthrough_openai_routes::assemble_openai_headers;
use betterlite_server_passthrough::passthrough_openai_routes::join_url_paths;
use betterlite_server_passthrough::passthrough_openai_routes::negotiated_subprotocol;
use betterlite_server_passthrough::passthrough_openai_routes::openai_websocket_target;
use betterlite_server_passthrough::passthrough_openai_routes::openai_ws_refusal;
use betterlite_server_passthrough::passthrough_openai_routes::testing::{
    ScriptedSocket, StaticAllowlists,
};
use indexmap::IndexMap;
use serde::Deserialize;
use serde_json::{Value, json};

pub(crate) struct Op;

#[derive(Deserialize)]
#[serde(tag = "function", rename_all = "snake_case")]
pub(crate) enum Input {
    JoinUrl {
        base: String,
        path: String,
        provider: String,
    },
    AssembleHeaders {
        api_key: Option<String>,
        path: String,
        extra_headers: Option<BTreeMap<String, String>>,
    },
    WsRefusal {
        value: Option<Value>,
        allowlists: Vec<Vec<String>>,
    },
    Subprotocol {
        header: Option<String>,
    },
    WsTarget {
        base: String,
        endpoint: String,
        query: String,
    },
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let result = match input {
            Input::JoinUrl {
                base,
                path,
                provider,
            } => join_url_result(base, path, provider)?,
            Input::AssembleHeaders {
                api_key,
                path,
                extra_headers,
            } => headers_result(api_key.as_deref(), path, extra_headers.as_ref())?,
            Input::WsRefusal { value, allowlists } => refusal_result(value.as_ref(), allowlists)?,
            Input::Subprotocol { header } => subprotocol_result(header.as_deref()),
            Input::WsTarget {
                base,
                endpoint,
                query,
            } => ws_target_result(base, endpoint, query)?,
        };
        Ok(json!({ "result": result }))
    }
}

fn join_url_result(base: &str, path: &str, provider: &str) -> Result<Value, Box<HelperError>> {
    let parsed = ProviderId::from_str(provider).or_value_error()?;
    Ok(json!(join_url_paths(base, path, parsed).or_value_error()?))
}

fn headers_result(
    api_key: Option<&str>,
    path: &str,
    extra_headers: Option<&BTreeMap<String, String>>,
) -> Result<Value, Box<HelperError>> {
    let source = RequestRouteSource {
        scope: None,
        url_path: path,
    };
    let extra: Option<IndexMap<String, String>> = extra_headers.map(|map| {
        map.iter()
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect()
    });
    let headers = assemble_openai_headers(api_key, &source, extra.as_ref());
    Ok(json!(headers))
}

fn refusal_result(
    value: Option<&Value>,
    allowlists: &[Vec<String>],
) -> Result<Value, Box<HelperError>> {
    let settings = websocket_settings(value)?;
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).or_value_error()?;
    let port = StaticAllowlists::new(allowlists.to_vec());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .or_value_error()?;
    Ok(
        match runtime.block_on(openai_ws_refusal(&settings, &key, &port)) {
            Some(refusal) => json!({
                "close_reason": refusal.close_reason,
                "message": refusal.message,
            }),
            None => Value::Null,
        },
    )
}

fn subprotocol_result(header: Option<&str>) -> Value {
    let socket = ScriptedSocket::new("/", "", header);
    json!(negotiated_subprotocol(&socket))
}

fn ws_target_result(base: &str, endpoint: &str, query: &str) -> Result<Value, Box<HelperError>> {
    Ok(json!(
        openai_websocket_target(base, endpoint, query).or_value_error()?
    ))
}

fn websocket_settings(
    value: Option<&Value>,
) -> Result<betterlite_config::sections::passthrough_websocket::Settings, Box<HelperError>> {
    let setting = value.cloned().unwrap_or(Value::Null);
    let raw: WebsocketRaw = serde_json::from_value(
        json!({"general_settings": {"enable_openai_websocket_passthrough": setting}}),
    )
    .or_value_error()?;
    raw.convert(&BTreeMap::<String, String>::new())
        .or_value_error()
}
