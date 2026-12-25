use betterlite_error::error::{ErrorClass, class_message};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_management::pre_call::failure::PreCallFailure;

#[derive(Debug, thiserror::Error)]
pub enum DecisionsRouteError {
    #[error("Invalid Decisions request: {detail}")]
    InvalidRequest { detail: String, model: String },
    #[error(transparent)]
    Pipeline(#[from] ProxyHookError),
    // common_processing_pre_call_logic's refusal with the data it stamped the call id into before the hook refused, which the shared handler reports as self.data
    #[error("{failure}")]
    PreCall {
        failure: PreCallFailure,
        data: Box<JsonMap>,
    },
    // an exception the server's own steps raised, such as a JSON shape that does not convert
    #[error("{}", class_message(.0))]
    Class(ErrorClass),
}

impl From<ErrorClass> for DecisionsRouteError {
    fn from(class: ErrorClass) -> Self {
        Self::Class(class)
    }
}
