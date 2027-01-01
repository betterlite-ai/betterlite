use std::future::Future;

use betterlite_config::sections::xai_identity;
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::api::batch_records::WireDecodeLimits;
use betterlite_openai::batches::BatchOperation;
use betterlite_openai::batches::error::{BatchesError, SdkError};
use betterlite_openai::batches::records::{BatchObject, BatchQuery};
use betterlite_openai::batches::sdk::{
    ClientSettings, Connection, Timeout, TimeoutError, TimeoutPhases,
};
use betterlite_openai::xai_batches::error::XaiBatchesError;
use betterlite_openai::xai_batches::execution::{CallContext, XaiBatches};
use serde::Serialize;

use super::{
    BatchCancelDispatch, BatchProviderCancelError, CancelTarget, OpenAiCancelCall, XaiCancelCall,
};
use crate::api::batch_provider_create::http::{BatchTransport, openai_batches};
use crate::api::batch_provider_list::BatchListProvider;
use crate::api::resource_sdk_settings::timeout::FineTuningTimeout;

// The three fields the openai SDK's classes read off a provider error object; the rest of the body is not on the native error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ErrorBody {
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub error_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub param: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl ErrorBody {
    // a status whose error object names none of the three fields has no body to hand on
    #[must_use]
    pub fn from_fields(
        error_type: Option<String>,
        param: Option<String>,
        code: Option<String>,
    ) -> Option<Self> {
        if error_type.is_none() && param.is_none() && code.is_none() {
            return None;
        }
        Some(Self {
            error_type,
            param,
            code,
        })
    }
}

// what one provider entry point reports when its executor ran and failed, or the build has none
#[derive(Debug, thiserror::Error)]
pub enum DispatchFailure {
    #[error("{message}")]
    Status {
        status: u16,
        message: String,
        body: Option<ErrorBody>,
    },
    #[error("{0}")]
    Connection(String),
    #[error(transparent)]
    Timeout(#[from] TimeoutError),
    #[error("provider `{provider}` has no batch listing or cancel call in this build")]
    Unsupported { provider: String },
}

impl DispatchFailure {
    // the status LiteLLM's raised exception carries; a lost connection is an APIConnectionError with none
    #[must_use]
    pub const fn status(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            Self::Connection(_) => None,
            Self::Timeout(_) | Self::Unsupported { .. } => Some(400),
        }
    }
}

impl BatchProviderCancelError<DispatchFailure> {
    // cancel_batch's own raises carry their fixed status, a provider failure its own
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        if let Self::Dispatch(failure) = self {
            return failure.status();
        }
        self.error_fields().map(|fields| fields.status)
    }
}

// The five provider entry points cancel_batch dispatches to: the two executors this build has, and the rest named; the SDK and the proxy share it.
impl BatchCancelDispatch for BatchTransport {
    type Error = DispatchFailure;

    fn cancel(
        &self,
        target: CancelTarget<'_>,
    ) -> impl Future<Output = Result<BatchObject, DispatchFailure>> + Send {
        let owned = target.clone();
        let transport = self.clone();
        async move {
            match owned {
                CancelTarget::OpenAi(call) => openai_cancel(&transport.client, &call).await,
                CancelTarget::Xai(call) => {
                    xai_cancel(&transport.client, &transport.xai, transport.limits, &call).await
                }
                CancelTarget::Azure(_) => Err(DispatchFailure::Unsupported {
                    provider: BatchListProvider::Azure.name().to_owned(),
                }),
                CancelTarget::Vertex(_) => Err(DispatchFailure::Unsupported {
                    provider: BatchListProvider::VertexAi.name().to_owned(),
                }),
                CancelTarget::Bedrock(_) => Err(DispatchFailure::Unsupported {
                    provider: "bedrock".to_owned(),
                }),
            }
        }
    }
}

// OpenAIBatchesAPI.cancel_batch, whose request is the batch id the provider branch read
async fn openai_cancel(
    client: &ProxiedClient,
    call: &OpenAiCancelCall<'_>,
) -> Result<BatchObject, DispatchFailure> {
    let values = call.values;
    let query = BatchQuery {
        batch_id: values.batch_id.to_owned(),
        extra_headers: values.request.extra_headers.clone(),
        extra_body: values.request.extra_body.clone(),
        timeout: None,
    };
    let connection = Connection {
        is_async: values.is_async,
        settings: ClientSettings {
            api_key: call.api_key.cloned(),
            api_base: Some(call.api_base.clone()),
            timeout: Some(sdk_timeout(values.timeout)),
            max_retries: values.max_retries,
            organization: call.organization.map(str::to_owned),
        },
        client: None,
    };
    openai_batches(client)
        .batch(connection, BatchOperation::Cancel(&query))
        .await
        .map_err(|error| dispatch_failure(ProviderFailure::OpenAi(&error)))
}

// XAIBatchesHandler.cancel_batch
async fn xai_cancel(
    client: &ProxiedClient,
    settings: &xai_identity::Settings,
    limits: WireDecodeLimits,
    call: &XaiCancelCall<'_>,
) -> Result<BatchObject, DispatchFailure> {
    let timeout = sdk_timeout(call.values.timeout).duration()?;
    let batches = XaiBatches {
        transport: client.clone(),
        settings: settings.clone(),
        limits,
    };
    let context = CallContext {
        api_base: call.api_base,
        api_key: call.api_key,
        timeout,
    };
    batches
        .cancel_batch(call.values.batch_id, context)
        .await
        .map_err(|error| dispatch_failure(ProviderFailure::Xai(&error)))
}

// the SDK error a provider call answered with, in its executor's own type
#[derive(Clone, Copy)]
pub enum ProviderFailure<'error> {
    OpenAi(&'error BatchesError),
    Xai(&'error XaiBatchesError),
}

// one shape for both executors: a provider status keeps its own message, anything else is a connection failure
const fn failure(status: Option<u16>, message: String) -> DispatchFailure {
    match status {
        Some(code) => DispatchFailure::Status {
            status: code,
            message,
            body: None,
        },
        None => DispatchFailure::Connection(message),
    }
}

// an SDK status keeps the provider's message and error object; every other SDK failure never reached it
#[must_use]
pub fn dispatch_failure(error: ProviderFailure<'_>) -> DispatchFailure {
    match error {
        ProviderFailure::OpenAi(BatchesError::Sdk {
            source:
                SdkError::Status {
                    status,
                    error_type,
                    param,
                    code,
                    message,
                },
        }) => DispatchFailure::Status {
            status: *status,
            message: message.clone(),
            body: ErrorBody::from_fields(error_type.clone(), param.clone(), code.clone()),
        },
        ProviderFailure::OpenAi(sdk) => failure(None, sdk.to_string()),
        ProviderFailure::Xai(sdk) => match sdk {
            XaiBatchesError::Status {
                status, message, ..
            } => failure(Some(*status), message.clone()),
            XaiBatchesError::MissingApiKey => failure(Some(401), sdk.to_string()),
            XaiBatchesError::InputFileRequired => failure(Some(400), sdk.to_string()),
            XaiBatchesError::Limit(_)
            | XaiBatchesError::Decode { .. }
            | XaiBatchesError::Transport { .. }
            | XaiBatchesError::Path { .. }
            | XaiBatchesError::Authorization { .. }
            | XaiBatchesError::BaseUrl { .. }
            | XaiBatchesError::Encode { .. } => failure(None, sdk.to_string()),
        },
    }
}

// the timeout an OpenAI SDK client takes: the seconds, or the phases it would apply per request
#[must_use]
pub const fn sdk_timeout(timeout: &FineTuningTimeout) -> Timeout {
    match timeout {
        FineTuningTimeout::Seconds(seconds) => Timeout::Seconds(*seconds),
        FineTuningTimeout::Structured(phases) => Timeout::Phases(TimeoutPhases {
            connect: phases.connect,
            read: phases.read,
            write: phases.write,
            pool: phases.pool,
        }),
    }
}
