use axum::response::{IntoResponse, Response};
use betterlite_auth::resolved_key::auth::AuthError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_guardrails::custom_code::error::CustomCodeGuardrailError;
use betterlite_server_base::json_body::BodyError;
use thiserror::Error;
use tokio::task::JoinError;

#[derive(Debug, Error)]
#[error(transparent)]
pub struct ComplianceRequestError(#[from] BodyError);

impl IntoResponse for ComplianceRequestError {
    fn into_response(self) -> Response {
        self.0.into_response()
    }
}

#[derive(Debug, Error)]
pub enum ComplianceFailure {
    #[error("{detail}")]
    Http { status: u16, detail: String },
    #[error(transparent)]
    Proxy(#[from] Box<ProxyException>),
    #[error("invalid chat messages: {0}")]
    Messages(#[source] serde_json::Error),
    #[error("could not load the rejection guardrail: {0}")]
    Guardrail(#[source] Box<CustomCodeGuardrailError>),
    #[error("the rejection guardrail compiler stopped")]
    Compiler(#[from] JoinError),
    #[error("could not prepare management authentication")]
    Auth(#[source] Box<AuthError>),
}
