use async_trait::async_trait;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::{JsonPost, ProxiedClient};

use crate::jev_classifier::wire::MAX_VERDICT_BYTES;

use super::{JevCall, JevHttpReply, JevReply, JevTransport, JevTransportError};

// HttpJevClassifierClient.evaluate over the workspace client: bearer header, no redirects, bounded body
pub struct HttpJevTransport {
    pub client: ProxiedClient,
}

#[async_trait]
impl JevTransport for HttpJevTransport {
    async fn call(&self, call: JevCall<'_>) -> Result<JevReply, JevTransport, JevTransportError> {
        let JevCall::Http(request) = call else {
            return Err(JevTransportError::Unsupported { kind: "http" });
        };
        let url = request
            .url
            .parse()
            .map_err(|_error| invalid_url(&request.url))?;
        let response = self
            .client
            .post_json(JsonPost {
                url,
                authorization: request.authorization.clone(),
                headers: Vec::new(),
                body: request.body.clone(),
                timeout: request.timeout,
                body_limit: MAX_VERDICT_BYTES,
            })
            .await
            .map_err(transport_error)?;
        Ok(JevReply::Http(Box::new(JevHttpReply {
            status: response.status,
            body: response.body,
            url: request.url.clone(),
        })))
    }
}

fn invalid_url(url: &str) -> JevTransportError {
    JevTransportError::Failed {
        message: format!("the Jev URL {url} is not valid"),
    }
}

pub(super) fn transport_error(error: HttpError) -> JevTransportError {
    match error {
        HttpError::Timeout => JevTransportError::Timeout,
        other @ (HttpError::Required { .. }
        | HttpError::DotSegment { .. }
        | HttpError::UnsupportedProxyScheme { .. }
        | HttpError::InvalidProxyUrl { .. }
        | HttpError::Client(_)
        | HttpError::Request(_)
        | HttpError::TooLarge { .. }) => JevTransportError::Failed {
            message: other.to_string(),
        },
    }
}
