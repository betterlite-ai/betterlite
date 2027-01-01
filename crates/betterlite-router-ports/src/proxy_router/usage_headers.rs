use std::error::Error;
use std::time::SystemTime;

use betterlite_router::model_catalog_lookup::error::LookupError;
use betterlite_router::model_group_usage::counters::UsageCounterCache;
use betterlite_router::model_group_usage::error::GroupUsageError;
use betterlite_router::model_group_usage::metadata::GroupMetadata;
use betterlite_router::model_group_usage::response_headers::{
    ResponseHeadersRequest, set_response_headers,
};
use betterlite_router::router_core::headers::Response;
use betterlite_sdk::call_setup::RequestMap;

use super::router::ProxyRouter;

pub struct UsagePorts<'call, M, C> {
    pub metadata: &'call M,
    pub cache: &'call C,
    pub now: SystemTime,
}

#[derive(Debug, thiserror::Error)]
pub enum StampError<MetadataError, CounterError>
where
    MetadataError: Error + 'static,
    CounterError: Error + 'static,
{
    #[error(transparent)]
    Lookup(#[from] LookupError),
    #[error(transparent)]
    Usage(#[from] GroupUsageError<MetadataError, CounterError>),
}

pub async fn stamp<'call, M, C>(
    router: &ProxyRouter,
    model_group: Option<&'call str>,
    args: &'call RequestMap,
    response: Response,
    ports: UsagePorts<'call, M, C>,
) -> Result<Response, StampError<M::Error, C::Error>>
where
    M: GroupMetadata,
    C: UsageCounterCache,
{
    let snapshot = router.catalog_snapshot();
    let rows = router
        .catalog_queries(&snapshot, &router.indexes_snapshot())
        .lookup
        .get_model_list(model_group, None)?;
    let request = ResponseHeadersRequest {
        response,
        model_group,
        request_kwargs: Some(args),
        model_list: Some(&rows),
        metadata: ports.metadata,
        cache: ports.cache,
        now: ports.now,
    };
    Ok(set_response_headers(request).await?)
}
