mod tests;

use std::time::Duration;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_mcp::server_health::ports::{ProbeClient, ProbeError};
use http::header::ACCEPT;
use http::{HeaderMap, HeaderValue, Method};
use url::Url;

pub struct HttpProbe(pub ProxiedClient);

impl ProbeClient for HttpProbe {
    async fn get_stream_status(
        &self,
        url: &str,
        accept: &str,
        timeout: Duration,
    ) -> Result<(), ProbeError> {
        // The request builder would otherwise turn URL userinfo into a Basic authorization header.
        let target = Url::parse(url)
            .ok()
            .filter(|parsed| parsed.username().is_empty() && parsed.password().is_none())
            .ok_or_else(|| ProbeError::Failed("InvalidURL".to_owned()))?;
        let media = HeaderValue::try_from(accept)
            .map_err(|_invalid| ProbeError::Failed("InvalidHeader".to_owned()))?;
        let request = OutboundRequest {
            method: Method::GET,
            url: target,
            query: Vec::new(),
            headers: HeaderMap::from_iter([(ACCEPT, media)]),
            body: RequestBody::Empty,
            deadline: timeout,
        };
        // Any response head proves reachability, even a challenge or redirect on a stream that never ends.
        self.0
            .send(request)
            .await
            .map(drop)
            .map_err(|error| probe_error(&error))
    }
}

fn probe_error(error: &TransportError) -> ProbeError {
    match error {
        TransportError::ConnectTimeout(_)
        | TransportError::Deadline(_)
        | TransportError::DrainTimeout { .. } => ProbeError::Timeout,
        TransportError::Connect(_) => ProbeError::Failed("ConnectError".to_owned()),
        TransportError::Request(_) | TransportError::HeadersTooLarge { .. } => {
            ProbeError::Failed("RemoteProtocolError".to_owned())
        }
        TransportError::Body(_) | TransportError::BodyTooLarge { .. } => {
            ProbeError::Failed("ReadError".to_owned())
        }
        TransportError::InvalidHeader { .. }
        | TransportError::MultipartContentType { .. }
        | TransportError::MultipartBoundaryHeader { .. }
        | TransportError::MultipartBoundary { .. }
        | TransportError::Build(_) => ProbeError::Failed("LocalProtocolError".to_owned()),
        TransportError::Rejected(_)
        | TransportError::Closed
        | TransportError::Mock(_)
        | TransportError::TooManyRedirects { .. }
        | TransportError::RedirectTarget { .. }
        | TransportError::RedirectUrl { .. }
        | TransportError::RedirectUserinfo
        | TransportError::RedirectScheme { .. }
        | TransportError::InsecureRedirect
        | TransportError::RedirectBody => ProbeError::Failed("RequestError".to_owned()),
    }
}
