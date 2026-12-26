use std::future::Future;

use betterlite_config::sections::xai_identity;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::batches::error::{BatchesError, SdkError};
use betterlite_openai::batches::http::{HttpBatchesClient, HttpConstructor};
use betterlite_openai::batches::records::{BatchCreate, BatchObject};
use betterlite_openai::batches::sdk::{ClientSettings, Connection, Timeout};
use betterlite_openai::batches::{BatchOperation, BatchesApi};
use betterlite_openai::xai_batches::error::XaiBatchesError;
use betterlite_openai::xai_batches::execution::{CallContext, XaiBatches};

use super::error::BatchProviderCreateError;
use super::transports::BatchCreateTransport;
use super::{BatchProvider, BatchProviderCreateCall, ProviderBatchCall};

// the BatchesApi both OpenAI entry points build over the shared pooled client
#[must_use]
pub fn openai_batches(client: &ProxiedClient) -> BatchesApi<HttpConstructor> {
    BatchesApi {
        constructor: HttpConstructor {
            transport: client.clone(),
            environment_key: None,
            environment_organization: None,
            environment_project: None,
        },
    }
}

// OpenAIBatchesAPI's constructor settings for a create call
fn openai_connection(call: &ProviderBatchCall) -> Connection<HttpBatchesClient> {
    Connection {
        is_async: call.is_async,
        settings: ClientSettings {
            api_key: call.api_key.clone(),
            api_base: call.api_base.clone(),
            timeout: Some(Timeout::Seconds(call.timeout)),
            max_retries: call.max_retries.map(i64::from),
            organization: call.organization.clone(),
        },
        client: None,
    }
}

// The four provider entry points create_batch calls, over the executors this build has; the SDK and the proxy share it
#[derive(Clone)]
pub struct BatchTransport {
    pub client: ProxiedClient,
    pub xai: xai_identity::Settings,
    pub limits: WireDecodeLimits,
}

impl BatchTransport {
    // XAIBatchesHandler.create_batch over the shared pooled client
    async fn xai_create(
        &self,
        call: &ProviderBatchCall,
    ) -> Result<BatchObject, BatchProviderCreateError> {
        let timeout = Timeout::Seconds(call.timeout)
            .duration()
            .map_err(|_source| INVALID_CALL)?;
        let batches = XaiBatches {
            transport: self.client.clone(),
            settings: self.xai.clone(),
            limits: self.limits,
        };
        let context = CallContext {
            api_base: call.api_base.as_deref(),
            api_key: call.api_key.as_ref(),
            timeout,
        };
        awaited_create(batches.create_batch(&call.body, context), xai_status).await
    }
}

impl BatchCreateTransport for BatchTransport {
    async fn create(
        &self,
        call: &BatchProviderCreateCall,
    ) -> Result<BatchObject, BatchProviderCreateError> {
        match call {
            // OpenAIBatchesAPI.create_batch is the short path, so it stays beside the dispatch
            BatchProviderCreateCall::OpenAiCompatible(inner) => {
                let request =
                    BatchCreate::from_request(&inner.body).map_err(|_source| INVALID_CALL)?;
                let operation = BatchOperation::Create(&request);
                awaited_create(
                    openai_batches(&self.client).batch(openai_connection(inner), operation),
                    create_status,
                )
                .await
            }
            BatchProviderCreateCall::Xai(inner) => self.xai_create(inner).await,
            BatchProviderCreateCall::ProviderConfig(inner) => {
                Err(BatchProviderCreateError::UnsupportedProvider {
                    provider: inner.provider,
                })
            }
            BatchProviderCreateCall::Azure(_) => {
                Err(BatchProviderCreateError::UnsupportedProvider {
                    provider: BatchProvider::Azure,
                })
            }
            BatchProviderCreateCall::VertexAi(_) => {
                Err(BatchProviderCreateError::UnsupportedProvider {
                    provider: BatchProvider::VertexAi,
                })
            }
        }
    }
}

// the request itself is what the provider would refuse, before any call goes out
const INVALID_CALL: BatchProviderCreateError = BatchProviderCreateError::Provider { status: 400 };

// both create executors turn a failure into the status its class carries
async fn awaited_create<Error, Fut>(
    future: Fut,
    status_of: fn(&Error) -> u16,
) -> Result<BatchObject, BatchProviderCreateError>
where
    Fut: Future<Output = Result<BatchObject, Error>>,
{
    future
        .await
        .map_err(|error| BatchProviderCreateError::Provider {
            status: status_of(&error),
        })
}

#[must_use]
pub const fn create_status(error: &BatchesError) -> u16 {
    match error {
        BatchesError::NotInitialized => 401,
        BatchesError::Sdk { source } => sdk_status(source),
        BatchesError::NotAsync | BatchesError::NotSync | BatchesError::Invalid { .. } => 500,
    }
}

#[must_use]
pub const fn sdk_status(error: &SdkError) -> u16 {
    if let SdkError::Status { status, .. } = error {
        return *status;
    }
    500
}

#[must_use]
pub const fn xai_status(error: &XaiBatchesError) -> u16 {
    match error {
        XaiBatchesError::MissingApiKey => 401,
        XaiBatchesError::InputFileRequired => 400,
        XaiBatchesError::Status { status, .. } => *status,
        XaiBatchesError::Limit(_)
        | XaiBatchesError::Decode { .. }
        | XaiBatchesError::Transport { .. }
        | XaiBatchesError::Path { .. }
        | XaiBatchesError::Authorization { .. }
        | XaiBatchesError::BaseUrl { .. }
        | XaiBatchesError::Encode { .. } => 500,
    }
}
