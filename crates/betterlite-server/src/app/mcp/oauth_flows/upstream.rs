pub(crate) mod tests;

use std::fmt::Display;
use std::time::Duration;

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::auth_flows::UpstreamForm;
use betterlite_server_mcp::mcp::dcr_flows::{TransportFailure, UpstreamHttp, UpstreamReply};
use form_urlencoded::Serializer;
use http::Method;
use http::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

const JSON_MEDIA_TYPE: &str = "application/json";
const FORM_MEDIA_TYPE: &str = "application/x-www-form-urlencoded";

// One of LiteLLM's special-provider clients over the shared transport: the Oauth2Register value posts JSON, the Oauth2Check value posts forms
pub struct UpstreamOauthClient {
    pub client: ProxiedClient,
    pub deadline: Duration,
}

impl UpstreamOauthClient {
    // LiteLLM's handlers follow redirects, and the whole body is read under the transport's limit
    pub(crate) async fn send(
        &self,
        method: Method,
        url: Url,
        headers: HeaderMap,
        body: RequestBody,
    ) -> Result<UpstreamResponse, TransportError> {
        let request = OutboundRequest {
            method,
            url,
            query: Vec::new(),
            headers,
            body,
            deadline: self.deadline,
        };
        let streamed = self.client.send_following(request).await?;
        streamed.buffered(self.client.limits.body_bytes).await
    }

    // a post that never got an answer is a transport failure, never a status
    async fn exchange(
        &self,
        url: &str,
        headers: HeaderMap,
        body: RequestBody,
    ) -> Result<UpstreamReply, TransportFailure> {
        let target = Url::parse(url).map_err(|error| transport_failure(&error))?;
        let answered = self
            .send(Method::POST, target, headers, body)
            .await
            .map_err(|error| transport_failure(&error))?;
        upstream_reply(answered)
    }
}

// the flows read a transport failure's message only, whatever failed underneath
fn transport_failure(error: &dyn Display) -> TransportFailure {
    TransportFailure {
        message: error.to_string(),
    }
}

// the status, the decoded text and its content type, as the flows read httpx's response
fn upstream_reply(answered: UpstreamResponse) -> Result<UpstreamReply, TransportFailure> {
    let content_type = answered
        .headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let text = String::from_utf8(answered.body).map_err(|error| transport_failure(&error))?;
    Ok(UpstreamReply {
        status: answered.status,
        body: text,
        content_type,
    })
}

impl UpstreamHttp for UpstreamOauthClient {
    async fn post_json(&self, url: &str, body: &Json) -> Result<UpstreamReply, TransportFailure> {
        let data = serde_json::to_vec(body).map_err(|error| transport_failure(&error))?;
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT, HeaderValue::from_static(JSON_MEDIA_TYPE));
        self.exchange(url, headers, RequestBody::Json(data)).await
    }
}

impl UpstreamForm for UpstreamOauthClient {
    async fn post_form(
        &self,
        url: &str,
        headers: &[(String, SecretString)],
        form: &[(String, SecretString)],
    ) -> Result<UpstreamReply, TransportFailure> {
        let mut sent = HeaderMap::new();
        for (name, value) in headers {
            let header_name = HeaderName::from_bytes(name.as_bytes())
                .map_err(|error| transport_failure(&error))?;
            let mut header_value = HeaderValue::from_str(value.expose_secret())
                .map_err(|error| transport_failure(&error))?;
            header_value.set_sensitive(true);
            sent.insert(header_name, header_value);
        }
        // the serializer is not Sync, so it is built and dropped inside this statement, before the post awaits
        let data = Serializer::new(String::new())
            .extend_pairs(
                form.iter()
                    .map(|(name, value)| (name.as_str(), value.expose_secret())),
            )
            .finish()
            .into_bytes();
        let body = RequestBody::Bytes {
            content_type: HeaderValue::from_static(FORM_MEDIA_TYPE),
            data,
        };
        self.exchange(url, sent, body).await
    }
}
