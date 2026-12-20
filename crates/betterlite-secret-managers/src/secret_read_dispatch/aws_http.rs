use std::future::ready;
use std::str::{Utf8Error, from_utf8};
use std::sync::Arc;

use http::StatusCode;
use http::header::ToStrError;
use http::status::InvalidStatusCode;
use secrecy::SecretString;
use thiserror::Error;

use super::http_transport::{
    HttpError, HttpExchange, HttpMethod, HttpRequest, RequestHeader, TlsVerification,
};
use crate::aws::request_signing::{
    AwsTransport, TransportError, TransportFuture, TransportRequest, TransportResponse,
};

pub struct AwsHttpTransport {
    pub exchange: Arc<dyn HttpExchange>,
}

#[derive(Debug, Error)]
pub enum AwsHttpError {
    #[error("the AWS request body is not valid UTF-8")]
    Body(#[source] Utf8Error),
    #[error("the signed request carries a header the Secrets Manager signer never writes: {0}")]
    HeaderName(String),
    #[error("the signed header value is not valid text")]
    HeaderValue(#[source] ToStrError),
    #[error("the AWS reply status is not valid")]
    Status(#[source] InvalidStatusCode),
    #[error(transparent)]
    Exchange(#[from] HttpError),
}

impl AwsHttpTransport {
    fn call(request: &TransportRequest<'_>) -> Result<HttpRequest, AwsHttpError> {
        let headers = request
            .headers
            .iter()
            .map(|(name, value)| {
                let canonical = match name.as_str() {
                    "authorization" => "authorization",
                    "content-type" => "content-type",
                    "x-amz-date" => "x-amz-date",
                    "x-amz-security-token" => "x-amz-security-token",
                    "x-amz-target" => "x-amz-target",
                    _ => return Err(AwsHttpError::HeaderName(name.as_str().to_owned())),
                };
                let text = value.to_str().map_err(AwsHttpError::HeaderValue)?;
                let header = match canonical {
                    "authorization" | "x-amz-security-token" => {
                        RequestHeader::Secret(SecretString::from(text.to_owned()))
                    }
                    _ => RequestHeader::Plain(text.to_owned()),
                };
                Ok((canonical, header))
            })
            .collect::<Result<Vec<_>, AwsHttpError>>()?;
        let body = from_utf8(request.body).map_err(AwsHttpError::Body)?;
        Ok(HttpRequest {
            method: HttpMethod::Post,
            url: request.url.to_owned(),
            headers,
            body: Some(SecretString::from(body)),
            timeout: request.timeout,
            // a redirect would send the signature to another host and invalidate it
            follow_redirects: false,
            tls: TlsVerification::Enabled,
            certificate: None,
            max_response_bytes: request.max_response_bytes,
        })
    }
}

impl AwsTransport for AwsHttpTransport {
    type Error = AwsHttpError;

    fn post<'request>(
        &'request self,
        request: TransportRequest<'request>,
    ) -> TransportFuture<'request, AwsHttpError> {
        let limit = request.max_response_bytes;
        let prepared = match Self::call(&request) {
            Ok(prepared) => prepared,
            Err(error) => return Box::pin(ready(Err(TransportError::Failed(error)))),
        };
        Box::pin(async move {
            let response = self
                .exchange
                .send(prepared)
                .await
                .map_err(|error| TransportError::Failed(AwsHttpError::Exchange(error)))?;
            let status = StatusCode::from_u16(response.status)
                .map_err(|error| TransportError::Failed(AwsHttpError::Status(error)))?;
            if response.body.len() > limit {
                return Err(TransportError::ResponseTooLarge);
            }
            Ok(TransportResponse {
                status,
                body: response.body,
            })
        })
    }
}
