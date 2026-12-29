use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_core::api::batch_list_route::page::BatchListRouteResult;
use betterlite_core::api::batch_provider_cancel::http::{
    DispatchFailure as CancelFailure, sdk_timeout,
};
use betterlite_core::api::batch_provider_cancel::{BatchCancelDispatch, CancelTarget};
use betterlite_core::api::batch_provider_create::error::BatchProviderCreateError;
use betterlite_core::api::batch_provider_create::http::BatchTransport;
use betterlite_core::api::batch_provider_create::transports::BatchCreateTransport;
use betterlite_core::api::batch_provider_create::{BatchProviderCreateCall, VertexCredentials};
use betterlite_core::api::batch_provider_list::call::{BatchListWindow, VertexBatchListCall};
use betterlite_core::api::batch_provider_read::BatchReadDispatch;
use betterlite_core::api::batch_provider_read::call::{
    BatchProviderReadCall, VertexReadCredentials,
};
use betterlite_core::api::batch_provider_read::http::DispatchFailure as ReadFailure;
use betterlite_core::api::request_body::JsonObject;
use betterlite_core::genai_setup::params::VertexCredentials as ListCredentials;
use betterlite_http::user_url::fetch::UserUrlFetcher;
use betterlite_http::user_url::validate::SystemResolver;
use betterlite_openai::batches::records::BatchObject;
use betterlite_openai::xai_batches::transformation::BatchListObject;
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::vertex_batch_create::fetch::SafeGet;
use jiff::tz::TimeZone;
use secrecy::ExposeSecret as _;
use uuid::Uuid;

use super::native::{NativeError, ServiceOperation};
use super::{
    BatchOperation, Services, VertexServicePrepared, VertexServiceRequest, VertexServiceResult,
};
use crate::operation::{OperationRequest, OperationResult};
use crate::prepared::PreparedRequest;

#[derive(Clone)]
pub struct Gateway {
    pub fallback: BatchTransport,
    pub urls: UserUrlFetcher<SystemResolver>,
    pub credentials: Arc<CredentialCache>,
}

impl Gateway {
    async fn job(
        &self,
        deployment: VertexServicePrepared,
        operation: BatchOperation<'_>,
        timeout: Option<Duration>,
    ) -> Result<VertexServiceResult, NativeError> {
        let transport = &self.fallback.client;
        let fetcher = SafeGet {
            urls: &self.urls,
            client: transport,
        };
        let services = Services {
            transport,
            fetcher: &fetcher,
            credentials: &self.credentials,
            local: &LocalTimeContext {
                zone: TimeZone::system(),
            },
        };
        let result = services
            .execute(
                &OperationRequest::VertexService(VertexServiceRequest),
                &PreparedRequest::VertexService(deployment),
                ServiceOperation::Batch { operation, timeout },
            )
            .await?;
        let OperationResult::VertexService(reply) = result else {
            return Err(NativeError::Unsupported);
        };
        Ok(reply)
    }

    async fn single(
        &self,
        deployment: VertexServicePrepared,
        operation: BatchOperation<'_>,
        timeout: Option<Duration>,
    ) -> Result<BatchObject, NativeError> {
        let VertexServiceResult::Batch(batch) = self.job(deployment, operation, timeout).await?
        else {
            return Err(NativeError::Unsupported);
        };
        Ok(*batch)
    }

    pub async fn list(
        &self,
        window: BatchListWindow,
        call: VertexBatchListCall,
    ) -> Result<BatchListRouteResult, NativeError> {
        let account = match call.vertex_credentials {
            Some(ListCredentials::Path(path)) => Some(path),
            Some(ListCredentials::ServiceAccount(fields)) => Some(serde_json::to_string(&fields)?),
            None => None,
        };
        let deployment = VertexServicePrepared::resolved(
            Some(call.api_base),
            call.vertex_project,
            call.vertex_location,
            account,
        )?;
        let operation = BatchOperation::List {
            after: window.after.as_deref(),
            limit: window.limit,
        };
        let VertexServiceResult::Batches(page) = self.job(deployment, operation, None).await?
        else {
            return Err(NativeError::Unsupported);
        };
        Ok(BatchListRouteResult {
            data: page.data,
            object: Some(BatchListObject::List),
            first_id: Some(page.first_id),
            last_id: Some(page.last_id),
            has_more: Some(page.has_more),
            next_page_token: Some(page.next_page_token),
            extra: JsonObject::new(),
        })
    }
}

impl BatchCreateTransport for Gateway {
    async fn create(
        &self,
        call: &BatchProviderCreateCall,
    ) -> Result<BatchObject, BatchProviderCreateError> {
        let BatchProviderCreateCall::VertexAi(input) = call else {
            return self.fallback.create(call).await;
        };
        let account = match &input.vertex_credentials {
            Some(VertexCredentials::Text(text)) => Some(text.expose_secret().to_owned()),
            Some(VertexCredentials::Fields(fields)) => {
                let document: BTreeMap<_, _> = fields
                    .iter()
                    .map(|(key, value)| (key, value.expose_secret()))
                    .collect();
                Some(
                    serde_json::to_string(&document)
                        .map_err(|_error| BatchProviderCreateError::Provider { status: 500 })?,
                )
            }
            None => None,
        };
        let failure = |error: NativeError| BatchProviderCreateError::Provider {
            status: error.status(),
        };
        let mut deployment = VertexServicePrepared::resolved(
            input.api_base.clone(),
            input.vertex_project.clone(),
            input.vertex_location.clone(),
            account,
        )
        .map_err(failure)?;
        deployment.custom_endpoint = input.custom_endpoint.unwrap_or_default();
        let operation = BatchOperation::Create {
            request: &input.body,
            display_id: Uuid::new_v4(),
        };
        self.single(deployment, operation, None)
            .await
            .map_err(failure)
    }
}

impl BatchReadDispatch for Gateway {
    type Error = ReadFailure;
    async fn retrieve(&self, call: &BatchProviderReadCall) -> Result<BatchObject, ReadFailure> {
        let BatchProviderReadCall::VertexAi(input) = call else {
            return self.fallback.retrieve(call).await;
        };
        let failure = |error: NativeError| ReadFailure::Status {
            status: error.status(),
            message: error.to_string(),
        };
        let account = match &input.vertex_credentials {
            Some(VertexReadCredentials::Path(path)) => Some(path.expose_secret().to_owned()),
            Some(VertexReadCredentials::ServiceAccount(fields)) => Some(
                serde_json::to_string(fields)
                    .map_err(|error| failure(NativeError::Encode(error)))?,
            ),
            None => None,
        };
        let deployment = VertexServicePrepared::resolved(
            Some(input.api_base.clone()),
            input.vertex_project.clone(),
            input.vertex_location.clone(),
            account,
        )
        .map_err(failure)?;
        let operation = BatchOperation::Retrieve {
            batch_id: &input.batch_id,
        };
        self.single(deployment, operation, None)
            .await
            .map_err(failure)
    }
}

impl BatchCancelDispatch for Gateway {
    type Error = CancelFailure;
    async fn cancel(&self, target: CancelTarget<'_>) -> Result<BatchObject, CancelFailure> {
        let CancelTarget::Vertex(input) = target else {
            return self.fallback.cancel(target).await;
        };
        let failure = |error: NativeError| CancelFailure::Status {
            status: error.status(),
            message: error.to_string(),
            body: None,
        };
        let deployment = VertexServicePrepared::resolved(
            input.api_base.map(str::to_owned),
            input.vertex_project.map(str::to_owned),
            input.vertex_location.map(str::to_owned),
            input
                .vertex_credentials
                .map(|text| text.expose_secret().to_owned()),
        )
        .map_err(failure)?;
        let operation = BatchOperation::Cancel {
            batch_id: input.values.batch_id,
        };
        let timeout = sdk_timeout(input.values.timeout).duration()?;
        self.single(deployment, operation, Some(timeout))
            .await
            .map_err(failure)
    }
}
