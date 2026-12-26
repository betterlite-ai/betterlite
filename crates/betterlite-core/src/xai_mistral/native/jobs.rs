use super::{Action, HeaderMap, NativeError, ProxiedClient, Reply, Response, header_map};
use betterlite_openai::xai_batches::execution::{CallContext, XaiBatches};

pub(super) async fn execute(
    service: &XaiBatches<ProxiedClient>,
    context: CallContext<'_>,
    action: Action<'_>,
) -> Result<Response, NativeError> {
    let body = match action {
        Action::Create(data) => Reply::Batch(Box::new(service.create_batch(data, context).await?)),
        Action::Retrieve(id) => Reply::Batch(Box::new(service.retrieve_batch(id, context).await?)),
        Action::Cancel(id) => Reply::Batch(Box::new(service.cancel_batch(id, context).await?)),
        Action::Batches(after, limit) => {
            Reply::Batches(Box::new(service.list_batches(context, after, limit).await?))
        }
        Action::Results(id) => {
            let result = service.batch_results_content(id, context).await?;
            return Ok(Response {
                status: result.status,
                headers: header_map(&result.headers.into_iter().collect())?,
                body: Reply::Bytes(result.body),
            });
        }
        Action::Upload(_) | Action::Delete(_) | Action::List(_) | Action::Read(_) => {
            return Err(NativeError::Unsupported);
        }
    };
    Ok(Response {
        status: 200,
        headers: HeaderMap::new(),
        body,
    })
}
