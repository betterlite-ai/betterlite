use std::future::Future;
use std::sync::Arc;

use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_logging::finops::cloudzero::delivery::transport::{
    BillingDropRequest, BillingTransport, Clock,
};
use chrono::{DateTime, Utc};
use http::header::{AUTHORIZATION, HeaderValue};
use http::{HeaderMap, Method};
use secrecy::ExposeSecret as _;
use url::Url;

#[derive(Debug, thiserror::Error)]
pub(crate) enum BillingPostError {
    #[error("the CloudZero billing drop is not serializable")]
    Json(#[from] serde_json::Error),
    #[error("the CloudZero billing endpoint URL is invalid")]
    Url(#[from] url::ParseError),
    #[error("the CloudZero authorization header is invalid")]
    Header(#[from] http::header::InvalidHeaderValue),
    #[error("the CloudZero billing endpoint is unreachable")]
    Transport(#[from] TransportError),
    #[error("the CloudZero billing endpoint answered with status {status}")]
    Status { status: u16 },
}

#[derive(Clone)]
pub(crate) struct ProxiedBillingTransport {
    pub(crate) client: Arc<ProxiedClient>,
}

impl BillingTransport for ProxiedBillingTransport {
    type Error = BillingPostError;

    fn post<'request>(
        &'request self,
        request: &'request BillingDropRequest<'request>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'request {
        async move {
            let url = Url::parse(request.url.expose_secret())?;
            let body = serde_json::to_vec(request.body)?;
            let mut headers = HeaderMap::new();
            headers.insert(
                AUTHORIZATION,
                HeaderValue::from_str(request.authorization.expose_secret())?,
            );
            let response = self
                .client
                .send_buffered(OutboundRequest {
                    method: Method::POST,
                    url,
                    query: Vec::new(),
                    headers,
                    body: RequestBody::Json(body),
                    deadline: request.timeout,
                })
                .await?;
            if (200..300).contains(&response.status) {
                return Ok(());
            }
            Err(BillingPostError::Status {
                status: response.status,
            })
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}
