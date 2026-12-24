use betterlite_a2a::agentcore_transform::AgentCoreError;
use betterlite_a2a::langflow_config::LangFlowError;
use betterlite_a2a::pydantic_ai_provider::ProviderError;
use betterlite_a2a::watsonx_run::config::ConfigError;
use betterlite_bedrock::agentcore_request::error::AgentCoreRequestError;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::aleph_alpha::error::AlephAlphaError;
use betterlite_sdk::call_wrapper::error::CallError;
use http::header::InvalidHeaderValue;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum A2aPortError {
    #[error("the A2A provider URL {url} is not a valid URL")]
    Url {
        url: String,
        #[source]
        source: url::ParseError,
    },
    #[error("an A2A provider request header cannot be sent")]
    Headers(#[source] http::Error),
    #[error("the A2A token request content type {content_type} cannot be sent")]
    ContentType {
        content_type: &'static str,
        #[source]
        source: InvalidHeaderValue,
    },
    #[error("the A2A provider request body could not be encoded")]
    Encode(#[source] serde_json::Error),
    #[error(transparent)]
    Transport(#[from] TransportError),
    #[error("the A2A agent answer is not JSON")]
    NotJson(#[source] serde_json::Error),
    #[error("the A2A provider stream failed after its headers arrived")]
    Read(#[source] HttpError),
    #[error("the AgentCore parameters cannot be read as Bedrock parameters")]
    Params(#[source] serde_json::Error),
    #[error("the AgentCore request could not be built")]
    AgentCore(#[source] Box<AgentCoreRequestError>),
    #[error("the AgentCore stream could not be read as lines")]
    Lines(#[source] Box<AlephAlphaError>),
}

#[derive(Debug, Error)]
pub enum A2aCompletionError {
    #[error("the A2A agent's litellm_params cannot be read as completion arguments")]
    Params(#[source] serde_json::Error),
    // a litellm.BadRequestError, which the A2A route answers with -32602 and HTTP 400
    #[error("the A2A completion was refused as a bad request")]
    BadRequest(#[source] Box<CallError>),
    #[error("the A2A completion failed")]
    Failed(#[source] Box<CallError>),
    #[error("the A2A completion answered in a shape the bridge did not ask for")]
    Unexpected,
    #[error("the A2A completion answer could not be decoded")]
    Decode(#[source] serde_json::Error),
}

// Each provider keeps its own error, so the route can still tell a BadRequestError (an AgentCore session id, a LangFlow 400) from the rest
#[derive(Debug, Error)]
pub enum A2aProviderError {
    #[error(transparent)]
    PydanticAI(Box<ProviderError<A2aPortError>>),
    #[error(transparent)]
    AgentCore(Box<AgentCoreError<A2aPortError>>),
    #[error(transparent)]
    LangFlow(Box<LangFlowError<A2aCompletionError>>),
    #[error(transparent)]
    Watsonx(Box<ConfigError<A2aPortError, A2aPortError>>),
    #[error("the A2A message parameters cannot be handed to the provider")]
    Params(#[source] serde_json::Error),
    #[error("the A2A provider answer could not be encoded")]
    Encode(#[source] serde_json::Error),
    #[error("the watsonx Orchestrate handler answered in the delivery the call did not ask for")]
    Delivery,
}

impl From<ProviderError<A2aPortError>> for A2aProviderError {
    fn from(error: ProviderError<A2aPortError>) -> Self {
        Self::PydanticAI(Box::new(error))
    }
}

impl From<AgentCoreError<A2aPortError>> for A2aProviderError {
    fn from(error: AgentCoreError<A2aPortError>) -> Self {
        Self::AgentCore(Box::new(error))
    }
}

impl From<LangFlowError<A2aCompletionError>> for A2aProviderError {
    fn from(error: LangFlowError<A2aCompletionError>) -> Self {
        Self::LangFlow(Box::new(error))
    }
}

impl From<ConfigError<A2aPortError, A2aPortError>> for A2aProviderError {
    fn from(error: ConfigError<A2aPortError, A2aPortError>) -> Self {
        Self::Watsonx(Box::new(error))
    }
}
