use std::future::Future;
use std::time::Duration;

use betterlite_openai::api::batch_records::CreateBatchRequest;
use betterlite_openai::batches::records::BatchObject;
use betterlite_vertex::cache_lookup::transport::CacheTransport;
use betterlite_vertex::token_cache::error::CredentialCacheError;
use betterlite_vertex::token_cache::probe::AccessToken;
use betterlite_vertex::vertex_batch_create::execution::{
    BatchCreateRequest, DEFAULT_CLIENT_DEADLINE, execute_batch_create, prepare_batch_create,
};
use betterlite_vertex::vertex_batch_create::fetch::ProtectedGet;
use betterlite_vertex::vertex_batch_lifecycle::cancel::{
    execute_batch_cancel, prepare_batch_cancel,
};
use betterlite_vertex::vertex_batch_lifecycle::error::VertexBatchLifecycleError;
use betterlite_vertex::vertex_batch_lifecycle::execution::BatchLifecycleRequest;
use betterlite_vertex::vertex_batch_lifecycle::list::{execute_batch_list, prepare_batch_list};
use betterlite_vertex::vertex_batch_lifecycle::retrieve::{
    execute_batch_retrieve, prepare_batch_retrieve,
};
use uuid::Uuid;

use super::{BatchOperation, Services, VertexServicePrepared, VertexServiceResult};

// LiteLLM's batch handler takes the token through the synchronous lookup on every call, async ones included
pub async fn run_batch<Transport, Fetch>(
    deployment: &VertexServicePrepared,
    operation: BatchOperation<'_>,
    timeout: Option<Duration>,
    services: &Services<'_, Transport, Fetch>,
) -> Result<VertexServiceResult, VertexBatchLifecycleError>
where
    Transport: CacheTransport,
    Fetch: ProtectedGet,
{
    let lookup = services.credentials.get_access_token(
        deployment.credentials.as_deref(),
        deployment.project.as_deref(),
    );
    // only the cancel POST forwards the timeout, as LiteLLM's cancel_batch does
    let lifecycle = BatchLifecycleRequest {
        api_base: deployment.api_base.as_deref(),
        project: deployment.project.as_deref(),
        location: deployment.location.as_deref(),
        timeout,
        max_retries: None,
    };
    let batch = match operation {
        BatchOperation::Create {
            request,
            display_id,
        } => create_batch(deployment, request, display_id, lookup, services).await?,
        BatchOperation::Retrieve { batch_id } => {
            let prepared = prepare_batch_retrieve(&lifecycle, batch_id, lookup).await?;
            execute_batch_retrieve(services.fetcher, prepared, services.local).await?
        }
        BatchOperation::List { after, limit } => {
            let prepared = prepare_batch_list(&lifecycle, after, limit, lookup).await?;
            let page = execute_batch_list(services.transport, prepared, services.local).await?;
            return Ok(VertexServiceResult::Batches(Box::new(page)));
        }
        BatchOperation::Cancel { batch_id } => {
            let prepared = prepare_batch_cancel(&lifecycle, batch_id, lookup).await?;
            execute_batch_cancel(services.transport, prepared, services.local).await?
        }
    };
    Ok(VertexServiceResult::Batch(Box::new(batch)))
}

async fn create_batch<Transport, Fetch, Lookup>(
    deployment: &VertexServicePrepared,
    request: &CreateBatchRequest,
    display_id: Uuid,
    lookup: Lookup,
    services: &Services<'_, Transport, Fetch>,
) -> Result<BatchObject, VertexBatchLifecycleError>
where
    Transport: CacheTransport,
    Fetch: ProtectedGet,
    Lookup: Future<Output = Result<AccessToken, CredentialCacheError>> + Send,
{
    let create = BatchCreateRequest {
        create: request,
        api_base: deployment.api_base.as_deref(),
        project: deployment.project.as_deref(),
        location: deployment.location.as_deref(),
        custom_endpoint: deployment.custom_endpoint,
        display_id,
        deadline: DEFAULT_CLIENT_DEADLINE,
        timeout: None,
        max_retries: None,
    };
    let prepared = prepare_batch_create(&create, lookup).await?;
    execute_batch_create(
        services.transport,
        services.fetcher,
        prepared,
        services.local,
    )
    .await
    .map_err(VertexBatchLifecycleError::from)
}
