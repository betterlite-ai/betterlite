use std::future::Future;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use http::Method;
use http::header::HeaderMap;
use url::{ParseError, Url};

use super::transport::{QueryRequest, Transport};

#[derive(Debug, thiserror::Error)]
pub enum HttpPrometheusError {
    #[error("the Prometheus URL is not valid")]
    Url(#[source] ParseError),
    #[error("the request to Prometheus failed")]
    Transport(#[source] TransportError),
    #[error("the Prometheus response body is larger than {limit} bytes")]
    BodyLimit {
        limit: usize,
        #[source]
        source: TransportError,
    },
}

const fn transport_failure(error: TransportError) -> HttpPrometheusError {
    if let TransportError::BodyTooLarge { limit } = &error {
        let body_limit = *limit;
        return HttpPrometheusError::BodyLimit {
            limit: body_limit,
            source: error,
        };
    }
    HttpPrometheusError::Transport(error)
}

#[derive(Debug)]
pub struct HttpPrometheusTransport {
    pub client: ProxiedClient,
}

impl HttpPrometheusTransport {
    async fn send(&self, request: QueryRequest) -> Result<Vec<u8>, HttpPrometheusError> {
        let QueryRequest {
            url,
            params,
            timeout,
            max_response_bytes,
        } = request;
        let parsed_url = Url::parse(&url).map_err(HttpPrometheusError::Url)?;
        let limits = TransportLimits {
            connect_timeout: self.client.limits.connect_timeout,
            read_timeout: timeout,
            body_bytes: max_response_bytes,
            header_bytes: self.client.limits.header_bytes,
        };
        let outbound = OutboundRequest {
            method: Method::GET,
            url: parsed_url,
            query: params
                .into_iter()
                .map(|(name, value)| (name.to_owned(), value))
                .collect(),
            headers: HeaderMap::new(),
            body: RequestBody::Empty,
            deadline: timeout,
        };
        let tuned = ProxiedClient {
            limits,
            ..self.client.clone()
        };
        let sent = tuned
            .send_following(outbound)
            .await
            .map_err(transport_failure)?;
        let response = sent
            .buffered(tuned.limits.body_bytes)
            .await
            .map_err(transport_failure)?;
        Ok(response.body)
    }
}

impl Transport for HttpPrometheusTransport {
    type Error = HttpPrometheusError;

    fn get(
        &self,
        request: QueryRequest,
    ) -> impl Future<Output = Result<Vec<u8>, HttpPrometheusError>> + Send {
        self.send(request)
    }
}

mod tests;
