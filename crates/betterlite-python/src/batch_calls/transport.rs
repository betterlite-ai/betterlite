use std::future::Future;

use betterlite_config::sections::xai_identity;
use betterlite_core::api::batch_provider_create::http::openai_batches;
use betterlite_core::api::batch_provider_read::call::{
    BatchProviderReadCall, OpenAiBatchReadCall, XaiBatchReadCall,
};
use betterlite_core::api::batch_provider_read::{BatchReadDispatch, BatchReadProvider};
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::batches::BatchOperation;
use betterlite_openai::batches::records::{BatchObject, BatchQuery};
use betterlite_openai::batches::sdk::{ClientSettings, Connection};
use betterlite_openai::xai_batches::execution::{CallContext, XaiBatches};

mod errors;

use super::error::DispatchFailure;

// The provider entry points retrieve_batch dispatches to: the two executors this build has, and the rest named.
pub(crate) struct BatchDispatch {
    pub(crate) client: ProxiedClient,
    pub(crate) xai: xai_identity::Settings,
    pub(crate) limits: WireDecodeLimits,
}

impl BatchReadDispatch for BatchDispatch {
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
