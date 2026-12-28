mod tests;

use betterlite_mcp::faults::{
    classify::{RejectedReply, classify_dcr_rejection, classify_token_rejection},
    render::{dcr_fault_detail, render_token_fault},
    types::{CredentialSource as Source, UpstreamOAuthFault},
};
use betterlite_mcp::oauth_resource::base_url::normalize_proxy_base_url;
use betterlite_server_base::request_host::RequestHost;
use betterlite_server_mcp::mcp::{
    dcr_flows::{CredentialSource, FaultRenderer, TokenFaultOutcome},
    oauth_routes::ports::{FlowBody, FlowReply, RequestParts},
};
use http::StatusCode;
use indexmap::IndexMap;

use std::fmt::Display;
use std::time::Duration;

use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_models::decisions::Json;
use betterlite_server_mcp::mcp::auth_flows::{RequestBase, UpstreamForm};
use betterlite_server_mcp::mcp::dcr_flows::{TransportFailure, UpstreamHttp, UpstreamReply};
use form_urlencoded::Serializer;
use http::Method;
use http::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use secrecy::{ExposeSecret as _, SecretString};
use url::Url;

const JSON_MEDIA_TYPE: &str = "application/json";
const FORM_MEDIA_TYPE: &str = "application/x-www-form-urlencoded";

// One of LiteLLM's special-provider clients over the shared transport: the Oauth2Register value posts JSON, the Oauth2Check value posts forms
#[derive(Clone)]
pub struct UpstreamOauthClient {
    pub client: ProxiedClient,
    pub deadline: Duration,
}

impl UpstreamOauthClient {
    // LiteLLM's handlers follow redirects, and a post that never got an answer is a transport failure, never a status
    async fn exchange(
        &self,
        url: &str,
        headers: HeaderMap,
        body: RequestBody,
    ) -> Result<UpstreamReply, TransportFailure> {
        let target = Url::parse(url).map_err(|error| transport_failure(&error))?;
        let request = OutboundRequest {
            method: Method::POST,
            url: target,
            query: Vec::new(),
            headers,
            body,
            deadline: self.deadline,
        };
        let answered = self
            .client
            .send_following(request)
            .await
            .map_err(|error| transport_failure(&error))?
            .buffered(self.client.limits.body_bytes)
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
            sent.append(header_name, header_value);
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

pub struct Faults;

impl FaultRenderer for Faults {
    fn dcr_rejection(&self, reply: &UpstreamReply, log_context: &str) -> (u16, Json) {
        let fault = classify_dcr_rejection(
            RejectedReply {
                status: reply.status,
                body: &reply.body,
            },
            log_context,
        );
        let (status, detail) = dcr_fault_detail(&fault);
        (status, Json::Text(detail))
    }

    fn token_rejection(
        &self,
        reply: &UpstreamReply,
        source: CredentialSource,
        log_context: &str,
    ) -> TokenFaultOutcome {
        let credentials = match source {
            CredentialSource::GatewayStored => Source::GatewayStored,
            CredentialSource::CallerSupplied => Source::CallerSupplied,
        };
        let fault = classify_token_rejection(
            RejectedReply {
                status: reply.status,
                body: &reply.body,
            },
            credentials,
            log_context,
        );
        TokenFaultOutcome {
            invalid_grant: matches!(&fault, UpstreamOAuthFault::CallerRejected { code, .. } if code == "invalid_grant"),
            reply: token_reply(&fault),
        }
    }

    fn protocol_fault(&self, note: &str) -> FlowReply {
        token_reply(&UpstreamOAuthFault::ProtocolFault {
            note: note.to_owned(),
        })
    }
}

fn token_reply(fault: &UpstreamOAuthFault) -> FlowReply {
    let rendered = render_token_fault(fault);
    let body = rendered.body;
    let mut fields = IndexMap::from([("error".to_owned(), Json::Text(body.error))]);
    if let Some(text) = body.error_description {
        fields.insert("error_description".to_owned(), Json::Text(text));
    }
    if let Some(uri) = body.error_uri {
        fields.insert("error_uri".to_owned(), Json::Text(uri));
    }
    let mut headers = HeaderMap::new();
    for (name, value) in rendered.headers {
        if let Ok(header) = HeaderName::from_bytes(name.as_bytes()) {
            headers.insert(header, HeaderValue::from_static(value));
        }
    }
    FlowReply {
        status: StatusCode::from_u16(rendered.status).unwrap_or(StatusCode::BAD_GATEWAY),
        body: FlowBody::Json(Json::Object(fields)),
        headers,
    }
}

pub(super) struct Base(pub String);

impl RequestBase for Base {
    fn request_base_url(&self, request: &RequestParts) -> String {
        // A resolved client IP cannot prove that the forwarding peer was trusted.
        normalize_proxy_base_url(&self.0).unwrap_or_else(|| {
            let host = RequestHost::read(&request.uri, &request.headers);
            host.base_url("").trim_end_matches('/').to_owned()
        })
    }
}
