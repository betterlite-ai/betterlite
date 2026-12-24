use std::fmt::Display;

use betterlite_config::tls::Verification;
use betterlite_core::agents::AgentCaller;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_proxy::agent_endpoints::a2a_forwarding::headers::{
    CallerIdentity, ForwardingInput, HeaderPairs, caller_identity_headers, forwarding_headers,
};
use betterlite_proxy::agent_endpoints::a2a_forwarding::{jsonrpc_error, validate_push_url};
use serde::Deserialize;
use serde_json::Value;
use tokio::runtime::Builder;

use betterlite_oracle_helper_api::error::HelperError;
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};

pub(crate) struct Op;

// LiteLLM raises both push url refusals as HTTPException(400)
const PUSH_URL_STATUS: u16 = 400;

#[derive(Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Input {
    JsonrpcError {
        request_id: Value,
        code: i64,
        message: String,
    },
    CallerIdentityHeaders {
        agent_caller: Option<AgentCaller>,
        user_id: Option<String>,
        team_id: Option<String>,
    },
    ForwardingHeaders {
        caller_identity: HeaderPairs,
        trace_id: Option<String>,
        agent_extra_headers: Option<HeaderPairs>,
        backend_auth: Option<HeaderPairs>,
    },
    ValidatePushUrl {
        url: String,
    },
}

fn failure<E>(class: &str, status: Option<u16>, error: E) -> Box<HelperError>
where
    E: Display,
{
    Box::new(HelperError {
        class: class.to_owned(),
        status,
        error_type: Some(None),
        param: Some(None),
        code: Some(None),
        message: error.to_string(),
    })
}

fn push_url(url: &str) -> HelperResult {
    let runtime = Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| failure("RuntimeError", None, error))?;
    let validator = UrlValidator::new(SystemResolver, &[], &Verification::Enabled);
    runtime
        .block_on(validate_push_url(&validator, url))
        .map_err(|error| failure("HTTPException", Some(PUSH_URL_STATUS), error))?;
    Ok(Value::Null)
}

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let shown = match input {
            Input::JsonrpcError {
                request_id,
                code,
                message,
            } => serde_json::to_value(jsonrpc_error(request_id, *code, message)),
            Input::CallerIdentityHeaders {
                agent_caller,
                user_id,
                team_id,
            } => serde_json::to_value(caller_identity_headers(&CallerIdentity {
                agent_caller: agent_caller.clone(),
                user_id: user_id.clone(),
                team_id: team_id.clone(),
            })),
            Input::ForwardingHeaders {
                caller_identity,
                trace_id,
                agent_extra_headers,
                backend_auth,
            } => serde_json::to_value(forwarding_headers(&ForwardingInput {
                caller_identity: caller_identity.clone(),
                trace_id: trace_id.clone(),
                agent_extra_headers: agent_extra_headers.clone(),
                backend_auth: backend_auth.clone(),
            })),
            Input::ValidatePushUrl { url } => return push_url(url),
        };
        shown.map_err(|error| failure("SerializationError", None, error))
    }
}
