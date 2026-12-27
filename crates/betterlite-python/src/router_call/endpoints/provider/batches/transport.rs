use betterlite_core::api::batch_provider_create::{
    BatchProviderCreateCall,
    error::BatchProviderCreateError,
    http::{BatchTransport, create_status, openai_batches},
    transports::BatchCreateTransport,
};
use betterlite_core::api::batch_provider_read::{
    BatchReadDispatch, call::BatchProviderReadCall, http::DispatchFailure,
};
use betterlite_openai::batches::{
    BatchOperation,
    error::{BatchesError, SdkError},
    records::{BatchCreate, BatchObject, BatchQuery},
    sdk::{ClientSettings, Connection, Timeout},
};
use betterlite_openai::files::error::StatusError;
use std::sync::{Mutex, PoisonError};

macro_rules! openai_batch {
    ($transport:ident, $call:ident, $base:expr, $timeout:expr, $retries:expr, $op:expr) => {{
        let settings = ClientSettings {
            api_key: $call.api_key.clone(),
            api_base: $base,
            timeout: Some($timeout),
            max_retries: $retries,
            organization: $call.organization.clone(),
        };
        $transport.openai($call.is_async, settings, $op).await
    }};
}

pub(super) struct Transport<'call> {
    pub(super) shared: &'call BatchTransport,
    // The core port returns a status-only failure, so this slot keeps each attempt's SDK fields.
    pub(super) rejected: &'call Mutex<Option<StatusError>>,
}

impl Transport<'_> {
    async fn openai(
        &self,
        is_async: bool,
        settings: ClientSettings,
        operation: BatchOperation<'_>,
    ) -> Result<BatchObject, BatchesError> {
        let client = Connection {
            is_async,
            settings,
            client: None,
        };
        let result = openai_batches(&self.shared.client)
            .batch(client, operation)
            .await;
        if let Err(BatchesError::Sdk { source }) = &result
            && let SdkError::Status {
                status,
                error_type,
                param,
                code,
                message,
            } = source
        {
            let mut saved = self.rejected.lock().unwrap_or_else(PoisonError::into_inner);
            *saved = Some(StatusError {
                status: *status,
                error_type: error_type.clone(),
                param: param.clone(),
                code: code.clone(),
                message: message.clone(),
            });
        }
        result
    }
}

impl BatchCreateTransport for Transport<'_> {
    async fn create(
        &self,
        call: &BatchProviderCreateCall,
    ) -> Result<BatchObject, BatchProviderCreateError> {
        let BatchProviderCreateCall::OpenAiCompatible(openai) = call else {
            return self.shared.create(call).await;
        };
        let request = BatchCreate::from_request(&openai.body)
            .map_err(|_missing| BatchProviderCreateError::Provider { status: 400 })?;
        openai_batch!(
            self,
            openai,
            openai.api_base.clone(),
            Timeout::Seconds(openai.timeout),
            openai.max_retries.map(i64::from),
            BatchOperation::Create(&request)
        )
        .map_err(|error| BatchProviderCreateError::Provider {
            status: create_status(&error),
        })
    }
}

impl BatchReadDispatch for Transport<'_> {
    type Error = DispatchFailure;

    async fn retrieve(&self, call: &BatchProviderReadCall) -> Result<BatchObject, DispatchFailure> {
        let BatchProviderReadCall::OpenAiCompatible(openai) = call else {
            return self.shared.retrieve(call).await;
        };
        let request = BatchQuery::from_request(&openai.request)?;
        openai_batch!(
            self,
            openai,
            Some(openai.api_base.clone()),
            openai.timeout.clone(),
            openai.max_retries,
            BatchOperation::Retrieve(&request)
        )
        .map_err(DispatchFailure::from)
    }
}
