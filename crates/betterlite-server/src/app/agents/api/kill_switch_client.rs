use std::future::{Future, ready};
use std::mem;
use std::str::from_utf8;
use std::time::Duration;

use betterlite_core::agents::AgentKillSwitchMethod;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::stream::{BodyStream, Lease};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::utf8_text::decode_replacing_invalid;
use betterlite_server_management::kill_switch_management::client::{
    KillSwitchHttpClient, KillSwitchResponse, KillSwitchSendOptions,
};
use betterlite_server_management::kill_switch_management::request::KillSwitchRequest;
use futures_util::StreamExt as _;
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue, InvalidHeaderName, InvalidHeaderValue};
use secrecy::ExposeSecret as _;
use thiserror::Error;
use url::Url;

mod tests;

// default_kill_switch_http_client: the proxy's shared outbound client, so the webhook goes through the same proxy policy
pub struct ProxiedKillSwitchClient {
    pub http: ProxiedClient,
}

#[derive(Debug, Error)]
pub enum KillSwitchClientError {
    #[error("the kill switch URL is not a URL the client can send to")]
    Url(#[source] url::ParseError),
    #[error("the kill switch header name {name:?} is not a valid header name")]
    HeaderName {
        name: String,
        #[source]
        source: InvalidHeaderName,
    },
    #[error("the kill switch header {name} holds a character a header cannot carry")]
    HeaderValue {
        name: String,
        #[source]
        source: InvalidHeaderValue,
    },
    #[error("the kill switch body could not be written as JSON")]
    Body(#[source] serde_json::Error),
    #[error(transparent)]
    Transport(TransportError),
    #[error(transparent)]
    Read(HttpError),
}

// the webhook's answer: the status read once, and the body until close hands the connection back
pub struct KillSwitchReply {
    status: u16,
    body: Option<(Lease, BodyStream)>,
    // the first bytes of a character the last chunk cut in two
    pending: Vec<u8>,
}

impl KillSwitchHttpClient for ProxiedKillSwitchClient {
    type Error = KillSwitchClientError;
    type Request = OutboundRequest;
    type Response = KillSwitchReply;

    fn build_request(
        &self,
        request: &KillSwitchRequest,
        timeout: Duration,
    ) -> Result<OutboundRequest, KillSwitchClientError> {
        let url = Url::parse(&request.url).map_err(KillSwitchClientError::Url)?;
        let mut headers = HeaderMap::new();
        for (name, value) in &request.headers {
            let header = HeaderName::from_bytes(name.as_bytes()).map_err(|source| {
                KillSwitchClientError::HeaderName {
                    name: name.clone(),
                    source,
                }
            })?;
            let mut text = HeaderValue::from_str(value.expose_secret()).map_err(|source| {
                KillSwitchClientError::HeaderValue {
                    name: name.clone(),
                    source,
                }
            })?;
            // configured headers carry the webhook's credentials, so none of them reaches a debug print
            text.set_sensitive(true);
            // httpx sends two names that differ only in case as two headers, so neither replaces the other
            headers.append(header, text);
        }
        // httpx's json= sends no body for None and sets application/json for a mapping
        let body = match &request.body {
            Some(fields) => {
                RequestBody::Json(serde_json::to_vec(fields).map_err(KillSwitchClientError::Body)?)
            }
            None => RequestBody::Empty,
        };
        Ok(OutboundRequest {
            method: http_method(&request.method),
            url,
            query: Vec::new(),
            headers,
            body,
            deadline: timeout,
        })
    }

    async fn send(
        &self,
        request: OutboundRequest,
        options: KillSwitchSendOptions,
    ) -> Result<KillSwitchReply, KillSwitchClientError> {
        let sent = if options.follow_redirects {
            self.http.send_following(request).await
        } else {
            self.http.send(request).await
        };
        let (head, lease, stream) = sent.map_err(KillSwitchClientError::Transport)?.into_parts();
        Ok(KillSwitchReply {
            status: head.status().as_u16(),
            body: Some((lease, stream)),
            pending: Vec::new(),
        })
    }
}

impl KillSwitchResponse for KillSwitchReply {
    type Error = KillSwitchClientError;

    fn status(&self) -> u16 {
        self.status
    }

    // httpx's aiter_text: a character split across two chunks comes out whole, and invalid bytes read as U+FFFD
    async fn next_text_chunk(&mut self) -> Option<Result<String, KillSwitchClientError>> {
        loop {
            let (_, stream) = self.body.as_mut()?;
            let Some(chunk) = stream.next().await else {
                // a body that ends inside a character still reads its bytes, as the decoder's final flush does
                let rest = mem::take(&mut self.pending);
                return (!rest.is_empty()).then(|| Ok(decode_replacing_invalid(&rest)));
            };
            match chunk {
                Ok(bytes) => self.pending.extend_from_slice(&bytes),
                Err(error) => return Some(Err(KillSwitchClientError::Read(error))),
            }
            let text = complete_text(&mut self.pending);
            // read_prefix ends the body at an empty chunk, so a chunk that only starts a character waits for the next
            if !text.is_empty() {
                return Some(Ok(text));
            }
        }
    }

    fn close(&mut self) -> impl Future<Output = Result<(), KillSwitchClientError>> + Send {
        self.body = None;
        ready(Ok(()))
    }
}

// the text of every whole character in the buffer; an unfinished last character stays behind for the next chunk
fn complete_text(pending: &mut Vec<u8>) -> String {
    // only the final invalid run can be a character the next chunk finishes, any earlier one is a U+FFFD already
    let unfinished = pending
        .utf8_chunks()
        .last()
        .map(|chunk| chunk.invalid())
        .filter(|invalid| from_utf8(invalid).is_err_and(|error| error.error_len().is_none()))
        .map_or(0, <[u8]>::len);
    let rest = pending.split_off(pending.len().saturating_sub(unfinished));
    let text = decode_replacing_invalid(pending);
    *pending = rest;
    text
}

const fn http_method(method: &AgentKillSwitchMethod) -> Method {
    match method {
        AgentKillSwitchMethod::Post => Method::POST,
        AgentKillSwitchMethod::Put => Method::PUT,
        AgentKillSwitchMethod::Patch => Method::PATCH,
        AgentKillSwitchMethod::Delete => Method::DELETE,
        AgentKillSwitchMethod::Get => Method::GET,
    }
}
