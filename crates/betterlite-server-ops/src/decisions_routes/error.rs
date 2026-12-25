use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_management::pre_call::failure::PreCallFailure;

#[derive(Debug, thiserror::Error)]
pub enum DecisionsRouteError {
    #[error("Invalid Decisions request: {detail}")]
    InvalidRequest { detail: String, model: String },
    #[error(transparent)]
    Pipeline(#[from] ProxyHookError),
    // common_processing_pre_call_logic's refusal, which the shared handler answers as it was raised
    #[error(transparent)]
    PreCall(#[from] PreCallFailure),
    // what route_request raised: the router's or litellm.adecisions' exception
    #[error(transparent)]
    Dispatch(Box<GenericError>),
}
