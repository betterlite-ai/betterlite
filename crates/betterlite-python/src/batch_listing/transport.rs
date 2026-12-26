use betterlite_config::sections::xai_identity;
use betterlite_core::api::batch_provider_cancel::http::{
    DispatchFailure, ProviderFailure, dispatch_failure,
};
use betterlite_core::api::batch_provider_create::http::openai_batches;
use betterlite_core::api::batch_provider_list::BatchListProvider;
use betterlite_core::api::batch_provider_list::call::{
    BatchListProviderCall, BatchListWindow, BatchProviderListCall, OpenAiBatchListCall,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::batches::records::BatchPage;
use betterlite_openai::batches::sdk::{ClientSettings, Connection};
use betterlite_openai::xai_batches::execution::{CallContext, XaiBatches};
use betterlite_openai::xai_batches::transformation::OpenAiBatchListResponse;
use serde::Serialize;

// the page a list call answered with, in the shape its own provider returns
#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(crate) enum ListAnswer {
    OpenAi(BatchPage),
    Xai(OpenAiBatchListResponse),
}

// The provider entry points list_batches dispatches to: the two executors this build has, and the rest named.
pub(crate) struct ListTransport {
    pub(crate) client: ProxiedClient,
    pub(crate) xai: xai_identity::Settings,
    pub(crate) limits: WireDecodeLimits,
}

impl ListTransport {
    pub(crate) async fn list(
        &self,
        call: &BatchProviderListCall,
        is_async: bool,
    ) -> Result<ListAnswer, DispatchFailure> {
        let window = &call.window;
        match &call.provider {
            BatchListProviderCall::OpenAiCompatible(inner) => {
                openai_list(self, inner, window, is_async)
                    .await
                    .map(ListAnswer::OpenAi)
            }
            // XAIBatchesHandler.list_batches
            BatchListProviderCall::Xai(inner) => {
                let timeout = window.timeout.duration()?;
                let batches = XaiBatches {
                    transport: self.client.clone(),
                    settings: self.xai.clone(),
                    limits: self.limits,
                };
                let context = CallContext {
                    api_base: inner.api_base.as_deref(),
                    api_key: inner.api_key.as_ref(),
                    timeout,
                };
                let page = batches
                    .list_batches(context, window.after.as_deref(), window.limit)
                    .await
                    .map_err(|error| dispatch_failure(ProviderFailure::Xai(&error)))?;
                Ok(ListAnswer::Xai(page))
            }
            BatchListProviderCall::Azure(_) => Err(DispatchFailure::Unsupported {
                provider: BatchListProvider::Azure.name().to_owned(),
            }),
            BatchListProviderCall::VertexAi(_) => Err(DispatchFailure::Unsupported {
                provider: BatchListProvider::VertexAi.name().to_owned(),
            }),
        }
    }
}

// OpenAIBatchesAPI.list_batches
async fn openai_list(
    transport: &ListTransport,
    call: &OpenAiBatchListCall,
    window: &BatchListWindow,
    is_async: bool,
) -> Result<BatchPage, DispatchFailure> {
    let connection = Connection {
        is_async,
        settings: ClientSettings {
            api_key: call.api_key.clone(),
            api_base: Some(call.api_base.clone()),
            timeout: Some(window.timeout.clone()),
            max_retries: call.max_retries,
            organization: call.organization.clone(),
        },
        client: None,
    };
    openai_batches(&transport.client)
        .list_batches(connection, window.after.as_deref(), window.limit)
        .await
        .map_err(|error| dispatch_failure(ProviderFailure::OpenAi(&error)))
}
