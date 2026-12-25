use crate::gdc_auth::error::GdcAuthError;
use betterlite_context::chat_config_selection::selection::ChatConfigError;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::params::ParameterError;
use betterlite_openai::bytez_wire::reply::BytezReplyError;
use std::io::Error as IoError;
use std::num::TryFromIntError;

use crate::operation::OperationError;
use betterlite_openai::agent_and_diffusion_hosts::{gradient::GradientError, heroku::HerokuError};
use betterlite_openai::bytez_wire::error::BytezConfigError;
use betterlite_openai::chat_content::ChatContentError;
use betterlite_openai::deepinfra::error::DeepInfraError;
use betterlite_openai::gdc_policy::GdcPolicyError;
use betterlite_openai::host_model_identity::error::HostModelIdentityError;
use betterlite_openai::hosted_chat_options::error::HostedChatOptionsError;
use betterlite_openai::json_provider_policy::error::JsonProviderPolicyError;

#[derive(Debug, thiserror::Error)]
pub enum BindingError {
    #[error("api_base is required for the {provider} provider")]
    MissingApiBase { provider: ProviderId },
    #[error(transparent)]
    BytezReply(#[from] BytezReplyError),
    #[error(transparent)]
    Integer(#[from] TryFromIntError),
    #[error(transparent)]
    GdcAuth(#[from] GdcAuthError),
    #[error(transparent)]
    Selection(#[from] ChatConfigError),
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Url(#[from] url::ParseError),
    #[error(transparent)]
    Header(#[from] http::Error),
    #[error(transparent)]
    Content(#[from] ChatContentError),
    #[error(transparent)]
    Descriptor(#[from] JsonProviderPolicyError),
    #[error(transparent)]
    Host(#[from] HostedChatOptionsError),
    #[error(transparent)]
    Identity(#[from] HostModelIdentityError),
    #[error(transparent)]
    Gradient(#[from] GradientError),
    #[error(transparent)]
    Heroku(#[from] HerokuError),
    #[error(transparent)]
    Deepinfra(#[from] DeepInfraError),
    #[error(transparent)]
    Gdc(#[from] GdcPolicyError),
    #[error(transparent)]
    Bytez(#[from] BytezConfigError),
}

impl From<BindingError> for OperationError {
    fn from(error: BindingError) -> Self {
        if let BindingError::Operation(operation) = error {
            return operation;
        }
        if let BindingError::Host(HostedChatOptionsError::UnsupportedParam { name })
        | BindingError::Gradient(GradientError::UnsupportedParam { name }) = error
        {
            return Self::Parameters {
                source: ParameterError::Unsupported {
                    model: String::new(),
                    names: vec![name],
                },
            };
        }
        if matches!(
            error,
            BindingError::Deepinfra(DeepInfraError::UnsupportedToolChoice)
        ) {
            return Self::Parameters {
                source: ParameterError::Unsupported {
                    model: String::new(),
                    names: vec![String::from("tool_choice")],
                },
            };
        }
        Self::Encode {
            source: serde_json::Error::io(IoError::other(error)),
        }
    }
}
