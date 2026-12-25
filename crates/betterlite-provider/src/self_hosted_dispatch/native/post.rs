use std::time::Duration;

use betterlite_http::error::HttpError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use http::HeaderMap;
use url::Url;

use crate::operation::OperationError;

use super::{SECRET_HEADERS, http_failure};

pub(super) async fn raw_post(
    client: &ProxiedClient,
    target: Url,
    headers: HeaderMap,
    data: Vec<u8>,
    deadline: Duration,
) -> Result<UpstreamResponse, OperationError> {
    let mut built = client
        .client
        .post(target)
        .timeout(deadline)
        .headers(headers)
        .body(data)
        .build()
        .map_err(|source| http_failure(HttpError::Request(source)))?;
    for (_name, value) in built
        .headers_mut()
        .iter_mut()
        .filter(|(name, _value)| SECRET_HEADERS.contains(&name.as_str()))
    {
        value.set_sensitive(true);
    }
    client
        .execute_buffered(built, client.limits.body_bytes)
        .await
        .map_err(http_failure)
}
