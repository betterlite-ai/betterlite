use betterlite_core::api::batch_provider_cancel::{
    BatchCancelDispatch, CancelTarget,
    http::{DispatchFailure as CancelFailure, ProviderFailure, dispatch_failure, sdk_timeout},
};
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
    decode::decode_batch_object,
    error::{BatchesError, SdkError},
    http::sdk_body,
    records::{BatchCreate, BatchObject, BatchQuery},
    sdk::{ClientSettings, Connection, Timeout, TimeoutError},
};
use betterlite_openai::files::error::StatusError;
use betterlite_sdk::call_wrapper::response_headers::ResponseHeaders;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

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
    pub(super) rejected: &'call Mutex<Option<Rejection>>,
}

pub(super) struct Rejection {
    pub(super) details: StatusError,
    pub(super) headers: ResponseHeaders,
}

impl Transport<'_> {
    async fn openai(
        &self,
        is_async: bool,
        mut settings: ClientSettings,
        operation: BatchOperation<'_>,
    ) -> Result<BatchObject, BatchesError> {
        set_deadline(&mut settings)?;
        let connection = Connection {
            is_async,
            settings,
            client: None,
        };
        let client = openai_batches(&self.shared.client)
            .get_openai_client(connection)?
            .ok_or(BatchesError::NotInitialized)?;
        let response = client.batch_response(operation).await?;
        let response_headers = (!(200..300).contains(&response.status))
            .then(|| ResponseHeaders::from(&response.headers));
        let result = sdk_body(response);
        if let (
            Err(SdkError::Status {
                status,
                error_type,
                param,
                code,
                message,
            }),
            Some(headers),
        ) = (&result, response_headers)
        {
            let mut saved = self.rejected.lock().unwrap_or_else(PoisonError::into_inner);
            *saved = Some(Rejection {
                details: StatusError {
                    status: *status,
                    error_type: error_type.clone(),
                    param: param.clone(),
                    code: code.clone(),
                    message: message.clone(),
                },
                headers,
            });
        }
        Ok(decode_batch_object(&result?)?)
    }
}

fn set_deadline(settings: &mut ClientSettings) -> Result<(), SdkError> {
    if let Some(timeout @ Timeout::Phases(phases)) = &settings.timeout {
        let other_phases = [phases.connect, phases.write, phases.pool];
        for seconds in other_phases.into_iter().flatten() {
            Duration::try_from_secs_f64(seconds)
                .map_err(|_invalid| SdkError::InvalidTimeout { seconds })?;
        }
        // The shared pooled client applies the read phase as a total deadline.
        let deadline = timeout
            .duration()
            .map_err(|TimeoutError::Invalid { seconds }| SdkError::InvalidTimeout { seconds })?;
        settings.timeout = Some(Timeout::Seconds(deadline.as_secs_f64()));
    }
    Ok(())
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

impl BatchCancelDispatch for Transport<'_> {
    type Error = CancelFailure;

    async fn cancel(&self, target: CancelTarget<'_>) -> Result<BatchObject, CancelFailure> {
        let CancelTarget::OpenAi(call) = target else {
            return self.shared.cancel(target).await;
        };
        let values = call.values;
        let request = BatchQuery {
            batch_id: values.batch_id.to_owned(),
            extra_headers: values.request.extra_headers.clone(),
            extra_body: values.request.extra_body.clone(),
            timeout: None,
        };
        let settings = ClientSettings {
            api_key: call.api_key.cloned(),
            api_base: Some(call.api_base),
            timeout: Some(sdk_timeout(values.timeout)),
            max_retries: values.max_retries,
            organization: call.organization.map(str::to_owned),
        };
        self.openai(values.is_async, settings, BatchOperation::Cancel(&request))
            .await
            .map_err(|error| dispatch_failure(ProviderFailure::OpenAi(&error)))
    }
}
