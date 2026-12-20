use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum DecisionsRouteError {
    #[error("Invalid Decisions request: {detail}")]
    InvalidRequest { detail: String, model: String },
    #[error(transparent)]
    Pipeline(#[from] ProxyHookError),
}
