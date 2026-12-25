use std::future::Future;

use betterlite_config::sections::xai_identity;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::batches::BatchOperation;
use betterlite_openai::batches::error::{BatchesError, SdkError};
use betterlite_openai::batches::records::{BatchObject, BatchQuery, MissingBatchField};
use betterlite_openai::batches::sdk::{ClientSettings, Connection, TimeoutError};
use betterlite_openai::xai_batches::error::XaiBatchesError;
use betterlite_openai::xai_batches::execution::{CallContext, XaiBatches};

use super::call::{BatchProviderReadCall, OpenAiBatchReadCall, XaiBatchReadCall};
use super::error::BatchProviderReadError;
use super::{BatchReadDispatch, BatchReadProvider};
use crate::api::batch_provider_create::http::{BatchTransport, openai_batches};

// what one provider entry point reports when its executor ran and failed, or the build has none
#[derive(Debug, thiserror::Error)]
pub enum DispatchFailure {
    #[error("{message}")]
    Status { status: u16, message: String },
    #[error("{0}")]
    Connection(String),
    #[error(transparent)]
    Request(#[from] MissingBatchField),
    #[error(transparent)]
    Timeout(#[from] TimeoutError),
    #[error("retrieving a batch from provider `{provider}` is not available in this build")]
    Unsupported { provider: String },
}

impl DispatchFailure {
    // the status LiteLLM's raised exception carries; a lost connection is an APIConnectionError with none
    #[must_use]
    pub const fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            Self::Connection(_) => None,
            Self::Request(_) | Self::Timeout(_) | Self::Unsupported { .. } => Some(400),
        }
    }
}

impl BatchProviderReadError<DispatchFailure> {
    // retrieve_batch's own raises carry their fixed status, a provider failure its own
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        if let Self::Dispatch(failure) = self {
            return failure.status();
        }
        self.error_fields().map(|fields| fields.status)
    }
}

// The provider entry points retrieve_batch dispatches to: the two executors this build has, and the rest named.
impl BatchReadDispatch for BatchTransport {
    type Error = DispatchFailure;

    fn retrieve(
        &self,
        call: &BatchProviderReadCall,
    ) -> impl Future<Output = Result<BatchObject, DispatchFailure>> + Send {
        let owned = call.clone();
        let client = self.client.clone();
        let xai = self.xai.clone();
        let limits = self.limits;
        async move {
            match owned {
                BatchProviderReadCall::OpenAiCompatible(inner) => {
                    openai_retrieve(&client, inner.as_ref()).await
                }
                BatchProviderReadCall::Xai(inner) => {
                    xai_retrieve(&client, &xai, limits, inner.as_ref()).await
                }
                BatchProviderReadCall::ProviderConfig(inner) => Err(DispatchFailure::Unsupported {
                    provider: inner.provider.name().to_owned(),
                }),
                BatchProviderReadCall::Azure(_) => Err(DispatchFailure::Unsupported {
                    provider: BatchReadProvider::Azure.name().to_owned(),
                }),
                BatchProviderReadCall::VertexAi(_) => Err(DispatchFailure::Unsupported {
                    provider: BatchReadProvider::VertexAi.name().to_owned(),
                }),
                BatchProviderReadCall::Anthropic(_) => Err(DispatchFailure::Unsupported {
                    provider: BatchReadProvider::Anthropic.name().to_owned(),
                }),
                BatchProviderReadCall::BedrockAsyncInvoke(_)
                | BatchProviderReadCall::BedrockModelInvocationJob(_) => {
                    Err(DispatchFailure::Unsupported {
                        provider: BatchReadProvider::Bedrock.name().to_owned(),
                    })
                }
            }
        }
    }
}

// OpenAIBatchesAPI.retrieve_batch
async fn openai_retrieve(
    client: &ProxiedClient,
    call: &OpenAiBatchReadCall,
) -> Result<BatchObject, DispatchFailure> {
    let query = BatchQuery::from_request(&call.request)?;
    let connection = Connection {
        is_async: call.is_async,
        settings: ClientSettings {
            api_key: call.api_key.clone(),
            api_base: Some(call.api_base.clone()),
            timeout: Some(call.timeout.clone()),
            max_retries: call.max_retries,
            organization: call.organization.clone(),
        },
        client: None,
    };
    openai_batches(client)
        .batch(connection, BatchOperation::Retrieve(&query))
        .await
        .map_err(DispatchFailure::from)
}

// XAIBatchesHandler.retrieve_batch
async fn xai_retrieve(
    client: &ProxiedClient,
    settings: &xai_identity::Settings,
    limits: WireDecodeLimits,
    call: &XaiBatchReadCall,
) -> Result<BatchObject, DispatchFailure> {
    let timeout = call.timeout.duration()?;
    let batches = XaiBatches {
        transport: client.clone(),
        settings: settings.clone(),
        limits,
    };
    let context = CallContext {
        api_base: call.api_base.as_deref(),
        api_key: call.api_key.as_ref(),
        timeout,
    };
    batches
        .retrieve_batch(&call.batch_id, context)
        .await
        .map_err(DispatchFailure::from)
}

// one shape for both executors: a provider status keeps its own message, anything else is a connection failure
const fn failure(status: Option<u16>, message: String) -> DispatchFailure {
    match status {
        Some(code) => DispatchFailure::Status {
            status: code,
            message,
        },
        None => DispatchFailure::Connection(message),
    }
}

impl From<BatchesError> for DispatchFailure {
    fn from(error: BatchesError) -> Self {
        // an SDK status keeps the provider's message; every other SDK failure never reached it
        if let BatchesError::Sdk {
            source: SdkError::Status {
                status, message, ..
            },
        } = &error
        {
            return Self::Status {
                status: *status,
                message: message.clone(),
            };
        }
        failure(None, error.to_string())
    }
}

impl From<XaiBatchesError> for DispatchFailure {
    fn from(error: XaiBatchesError) -> Self {
        match &error {
            XaiBatchesError::Status {
                status, message, ..
            } => Self::Status {
                status: *status,
                message: message.clone(),
            },
            XaiBatchesError::MissingApiKey => failure(Some(401), error.to_string()),
            XaiBatchesError::InputFileRequired => failure(Some(400), error.to_string()),
            XaiBatchesError::Limit(_)
            | XaiBatchesError::Decode { .. }
            | XaiBatchesError::Transport { .. }
            | XaiBatchesError::Path { .. }
            | XaiBatchesError::Authorization { .. }
            | XaiBatchesError::BaseUrl { .. }
            | XaiBatchesError::Encode { .. } => failure(None, error.to_string()),
        }
    }
}
