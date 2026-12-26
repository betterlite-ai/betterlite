mod azure;
pub(super) mod bedrock;

use async_trait::async_trait;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_core::api::api_boundaries::ApiLimits;
use betterlite_core::api::batch_create_route::text_of;
use betterlite_core::api::batch_provider_cancel::service::BatchProviderCancel;
use betterlite_core::api::batch_provider_cancel::{
    BatchCancelDispatch, BatchProviderCancelError, CancelTarget, OpenAiCancelCall, VertexCancelCall,
};
use betterlite_core::api::batch_provider_create::http::{BatchTransport, openai_batches};
use betterlite_core::api::batch_provider_read::http::DispatchFailure;
use betterlite_core::api::batch_routes::{BATCH_ID, cancel_input};
use betterlite_core::api::resource_sdk_settings::timeout::FineTuningTimeout;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::BatchOperation;
use betterlite_openai::batches::records::{BatchObject, BatchQuery};
use betterlite_openai::batches::sdk::{ClientSettings, Connection, Timeout, TimeoutPhases};
use betterlite_openai::xai_batches::execution::{CallContext, XaiBatches};
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::vertex_batch_lifecycle::cancel::{
    execute_batch_cancel, prepare_batch_cancel,
};
use betterlite_vertex::vertex_batch_lifecycle::error::VertexBatchLifecycleError;
use betterlite_vertex::vertex_batch_lifecycle::execution::BatchLifecycleRequest;
use chrono::Utc;
use jiff::tz::TimeZone;
use secrecy::{ExposeSecret as _, SecretString};
use std::sync::Arc;

use crate::api::batch_create_route::provider::{ProviderBatchCall, batch_transport};
use crate::server::chat_setup::vertex_embedding::vertex_credential_cache;
use crate::state::ServerState;

pub(super) struct Cancellation {
    service: BatchProviderCancel<Dispatch>,
}

struct Dispatch {
    transport: BatchTransport,
    vertex: CredentialCache,
    aws: AwsCredentialChain,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum CancelError {
    #[error("invalid cancellation parameter: {0}")]
    Input(#[source] serde_json::Error),
    #[error("the batch_id parameter is missing")]
    MissingId,
    #[error(transparent)]
    Provider(Box<BatchProviderCancelError<DispatchFailure>>),
}

impl CancelError {
    pub(super) fn status(&self) -> Option<u16> {
        match self {
            Self::MissingId | Self::Input(_) => Some(400),
            Self::Provider(error) => match error.as_ref() {
                BatchProviderCancelError::Dispatch(source) => source.status(),
                BatchProviderCancelError::Limits(_)
                | BatchProviderCancelError::Secret(_)
                | BatchProviderCancelError::Timeout(_)
                | BatchProviderCancelError::Unsupported { .. } => {
                    error.error_fields().map(|fields| fields.status)
                }
            },
        }
    }
}

impl Cancellation {
    pub(super) fn new(server: &ServerState) -> Self {
        let limits = ApiLimits::default();
        let dispatch = Dispatch {
            transport: batch_transport(server, limits),
            vertex: vertex_credential_cache(server),
            aws: server.shared.aws_credentials.clone(),
        };
        let service = BatchProviderCancel {
            clock: Arc::new(|| Utc::now().timestamp()),
            dispatch,
            limits,
            settings: server.config.sections.batch_provider_cancel.clone(),
            secrets: server.shared.live_secrets.clone(),
        };
        Self { service }
    }

    pub(super) async fn execute(
        &self,
        data: &JsonObject,
        provider: &str,
        id: &str,
        team_key: Option<SecretString>,
    ) -> Result<BatchObject, CancelError> {
        let input = cancel_input(data, provider, id, team_key).map_err(CancelError::Input)?;
        let result = Box::pin(self.service.run(&input)).await;
        result
            .map(|output| output.batch)
            .map_err(|error| CancelError::Provider(Box::new(error)))
    }
}

#[async_trait]
impl ProviderBatchCall for Cancellation {
    type Error = CancelError;
    async fn call_provider(
        &self,
        data: &JsonObject,
        provider: &str,
    ) -> Result<BatchObject, CancelError> {
        let id = text_of(data, BATCH_ID).ok_or(CancelError::MissingId)?;
        self.execute(data, provider, &id, None).await
    }
    fn failure_status(error: &CancelError) -> u16 {
        error.status().unwrap_or(500)
    }
}

impl BatchCancelDispatch for Dispatch {
    type Error = DispatchFailure;

    async fn cancel(&self, target: CancelTarget<'_>) -> Result<BatchObject, DispatchFailure> {
        let transport = &self.transport;
        match target {
            CancelTarget::OpenAi(call) => self.openai(call).await,
            CancelTarget::Xai(call) => {
                let context = CallContext {
                    api_base: call.api_base,
                    api_key: call.api_key,
                    timeout: timeout(call.values.timeout).duration()?,
                };
                let service = XaiBatches {
                    settings: transport.xai.clone(),
                    limits: transport.limits,
                    transport: transport.client.clone(),
                };
                Ok(service.cancel_batch(call.values.batch_id, context).await?)
            }
            CancelTarget::Azure(call) => azure::send(&transport.client, call).await,
            CancelTarget::Bedrock(call) => {
                Box::pin(bedrock::send(&transport.client, &self.aws, call)).await
            }
            CancelTarget::Vertex(call) => Box::pin(self.vertex(call)).await,
        }
    }
}

impl Dispatch {
    async fn openai(&self, call: OpenAiCancelCall<'_>) -> Result<BatchObject, DispatchFailure> {
        let query = BatchQuery::from_request(call.values.request)?;
        let settings = ClientSettings {
            api_base: Some(call.api_base),
            api_key: call.api_key.cloned(),
            organization: call.organization.map(str::to_owned),
            max_retries: call.values.max_retries,
            timeout: Some(timeout(call.values.timeout)),
        };
        let connection = Connection {
            settings,
            client: None,
            is_async: call.values.is_async,
        };
        Ok(openai_batches(&self.transport.client)
            .batch(connection, BatchOperation::Cancel(&query))
            .await?)
    }

    async fn vertex(&self, call: VertexCancelCall<'_>) -> Result<BatchObject, DispatchFailure> {
        let configured = call
            .vertex_credentials
            .map(|value| ConfiguredCredentials::from_text(value.expose_secret().to_owned()))
            .transpose()
            .map_err(|error| DispatchFailure::Status {
                status: 400,
                message: error.to_string(),
            })?;
        let lookup = self
            .vertex
            .get_access_token(configured.as_ref(), call.vertex_project);
        let request = BatchLifecycleRequest {
            api_base: call.api_base,
            project: call.vertex_project,
            location: call.vertex_location,
            timeout: Some(timeout(call.values.timeout).duration()?),
            max_retries: call
                .values
                .max_retries
                .and_then(|count| u32::try_from(count).ok()),
        };
        let failure = |error: VertexBatchLifecycleError| DispatchFailure::Status {
            status: error.status_code(),
            message: error.to_string(),
        };
        let prepared = prepare_batch_cancel(&request, call.values.batch_id, lookup)
            .await
            .map_err(failure)?;
        let local = LocalTimeContext {
            zone: TimeZone::UTC,
        };
        execute_batch_cancel(&self.transport.client, prepared, &local)
            .await
            .map_err(failure)
    }
}

// B006 bounds the whole request with a single deadline, using the SDK read phase.
pub(super) const fn timeout(value: &FineTuningTimeout) -> Timeout {
    match value {
        FineTuningTimeout::Seconds(seconds) => Timeout::Seconds(*seconds),
        FineTuningTimeout::Structured(phases) => Timeout::Phases(TimeoutPhases {
            connect: phases.connect,
            read: phases.read,
            write: phases.write,
            pool: phases.pool,
        }),
    }
}
