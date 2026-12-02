use std::error::Error;
use std::future::Future;
use std::time::Duration;

use betterlite_openai::batches::records::BatchObject;
use tokio::time::timeout;

use super::error::BatchRouteSupportError;
use super::input::CreateProviderBatchCall;
use super::lookup::{ManagedFileStorageLookup, resolve_managed_storage_url};
use super::result::CreatedProviderBatch;

// Router.acreate_batch behind a port: betterlite-core cannot depend on the SDK crate that owns the router
pub trait ProviderBatchCreate: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn create_batch(
        &self,
        request: serde_json::Map<String, serde_json::Value>,
    ) -> impl Future<Output = Result<BatchObject, Self::Error>> + Send;
}

// _create_provider_batch_for_managed_file: the router creates the batch and the answer keeps the two ids the caller knows
pub async fn create_provider_batch<Provider>(
    provider: &Provider,
    files: Option<&dyn ManagedFileStorageLookup>,
    call: &CreateProviderBatchCall,
    deadline: Duration,
) -> Result<CreatedProviderBatch, BatchRouteSupportError<Provider::Error>>
where
    Provider: ProviderBatchCreate,
{
    let (resolved_storage_url, diagnostics) =
        resolve_managed_storage_url(files, &call.input_file_id, deadline).await;
    let encoded = serde_json::to_value(&call.create_batch_data)
        .map_err(|source| BatchRouteSupportError::Encode { source })?;
    let mut request = serde_json::from_value::<serde_json::Map<String, serde_json::Value>>(encoded)
        .map_err(|source| BatchRouteSupportError::Encode { source })?;
    let input_file_id = resolved_storage_url.unwrap_or_else(|| call.input_file_id.clone());
    request.insert(
        "input_file_id".to_owned(),
        serde_json::Value::String(input_file_id),
    );
    request.insert(
        "disable_fallbacks".to_owned(),
        serde_json::Value::Bool(true),
    );
    let mut batch = match timeout(deadline, provider.create_batch(request)).await {
        Ok(Ok(batch)) => batch,
        Ok(Err(source)) => {
            return Err(BatchRouteSupportError::Provider {
                diagnostics,
                source,
            });
        }
        Err(_elapsed) => {
            return Err(BatchRouteSupportError::ProviderDeadline {
                deadline,
                diagnostics,
            });
        }
    };
    batch.input_file_id.clone_from(&call.input_file_id);
    Ok(CreatedProviderBatch {
        batch,
        unified_file_id: call.unified_file_id.clone(),
        diagnostics,
    })
}
