mod tests;

use std::time::Duration;

use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_mcp::server_health::ports::{ProbeClient, ProbeError};
use http::header::ACCEPT;
use tokio::time;

// the httpx exception names LiteLLM reports for a GET that reads no body
const CONNECT_ERROR: &str = "ConnectError";
const PROXY_ERROR: &str = "ProxyError";
const LOCAL_PROTOCOL_ERROR: &str = "LocalProtocolError";
const REMOTE_PROTOCOL_ERROR: &str = "RemoteProtocolError";

// _probe_http_reachability's GET over the server's client: no auth header, no redirect followed, any status reachable
pub struct ServerProbe {
    pub client: ProxiedClient,
}

impl ProbeClient for ServerProbe {
    async fn get_stream_status(
        &self,
        url: &str,
        accept: &str,
        timeout: Duration,
    ) -> Result<(), ProbeError> {
        let request = self
            .client
            .client
            .get(url)
            .header(ACCEPT, accept)
            .build()
            .map_err(|error| probe_failure(&HttpError::Request(error)))?;
        // the response is dropped unread, as LiteLLM leaves its stream block without reading
        match time::timeout(timeout, self.client.execute(request)).await {
            Ok(Ok(_response)) => Ok(()),
            Ok(Err(error)) => Err(probe_failure(&error)),
            Err(_elapsed) => Err(ProbeError::Timeout),
        }
    }
}

// asyncio.TimeoutError and httpx.TimeoutException are the timeout; any other exception reports its type name
fn probe_failure(error: &HttpError) -> ProbeError {
    match error {
        HttpError::Timeout => ProbeError::Timeout,
        HttpError::Request(source) | HttpError::Client(source) if source.is_timeout() => {
            ProbeError::Timeout
        }
        HttpError::Request(source) | HttpError::Client(source) if source.is_connect() => {
            ProbeError::Failed(CONNECT_ERROR.to_owned())
        }
        HttpError::Request(source) | HttpError::Client(source) if source.is_builder() => {
            ProbeError::Failed(LOCAL_PROTOCOL_ERROR.to_owned())
        }
        HttpError::UnsupportedProxyScheme { .. } | HttpError::InvalidProxyUrl { .. } => {
            ProbeError::Failed(PROXY_ERROR.to_owned())
        }
        HttpError::Required { .. } | HttpError::DotSegment { .. } => {
            ProbeError::Failed(LOCAL_PROTOCOL_ERROR.to_owned())
        }
        HttpError::Request(_) | HttpError::Client(_) | HttpError::TooLarge { .. } => {
            ProbeError::Failed(REMOTE_PROTOCOL_ERROR.to_owned())
        }
    }
}
