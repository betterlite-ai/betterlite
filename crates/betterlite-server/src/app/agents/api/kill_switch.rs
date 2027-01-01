use std::future::{Future, ready};
use std::time::Duration;

use axum::http::header::{InvalidHeaderName, InvalidHeaderValue};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method};
use betterlite_core::agents::AgentKillSwitchMethod;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::stream::BodyStream;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_server_management::kill_switch_management::client::{
    KillSwitchHttpClient, KillSwitchResponse, KillSwitchSendOptions,
};
use betterlite_server_management::kill_switch_management::request::KillSwitchRequest;
use encoding_rs::{Decoder, UTF_8};
use futures_util::StreamExt as _;
use futures_util::stream::Fuse;
use secrecy::ExposeSecret as _;
use thiserror::Error;
use url::Url;

mod tests;

#[derive(Debug, Error)]
pub enum KillSwitchClientError {
    #[error("the kill switch URL is not valid")]
    Url(#[source] url::ParseError),
    #[error("the kill switch header {name} has an invalid name")]
    HeaderName {
        name: String,
        #[source]
        source: InvalidHeaderName,
    },
    #[error("the kill switch header {name} has an invalid value")]
    HeaderValue {
        name: String,
        #[source]
        source: InvalidHeaderValue,
    },
    #[error("the kill switch body could not be encoded")]
    Body(#[source] serde_json::Error),
    #[error(transparent)]
    Transport(TransportError),
    #[error("the kill switch response body failed")]
    Read(#[source] HttpError),
    #[error("the kill switch response chunk is too large to decode")]
    ChunkTooLarge,
}

// LiteLLM's get_async_httpx_client(AgentKillSwitch): the proxy's one outbound client, so proxy and TLS settings apply
pub struct ServerKillSwitchClient {
    pub http: ProxiedClient,
}

impl KillSwitchHttpClient for ServerKillSwitchClient {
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
            text.set_sensitive(true);
            headers.append(header, text);
        }
        // httpx sends json=None as no body at all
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
        let response = sent.map_err(KillSwitchClientError::Transport)?;
        Ok(KillSwitchReply {
            status: response.response.status().as_u16(),
            body: response.body_stream().fuse(),
            // Python's utf-8 codec keeps a leading byte-order mark as U+FEFF
            decoder: UTF_8.new_decoder_without_bom_handling(),
            finished: false,
        })
    }
}

// The streamed answer: httpx's aiter_text decodes incrementally, so a character split across two reads comes out whole.
pub struct KillSwitchReply {
    pub status: u16,
    pub body: Fuse<BodyStream>,
    pub decoder: Decoder,
    pub finished: bool,
}

impl KillSwitchResponse for KillSwitchReply {
    type Error = KillSwitchClientError;

    fn status(&self) -> u16 {
        self.status
    }

    async fn next_text_chunk(&mut self) -> Option<Result<String, KillSwitchClientError>> {
        while !self.finished {
            let (bytes, last) = match self.body.next().await {
                Some(Ok(bytes)) => (bytes, false),
                Some(Err(error)) => return Some(Err(KillSwitchClientError::Read(error))),
                None => (Vec::new(), true),
            };
            self.finished = last;
            let Some(capacity) = self.decoder.max_utf8_buffer_length(bytes.len()) else {
                return Some(Err(KillSwitchClientError::ChunkTooLarge));
            };
            let mut text = String::with_capacity(capacity);
            let (_coder, _read, _replaced) = self.decoder.decode_to_string(&bytes, &mut text, last);
            // a read that ends inside a character yields nothing yet, and an empty chunk would end the caller's loop
            if !text.is_empty() {
                return Some(Ok(text));
            }
        }
        None
    }

    // dropping the reply releases the connection, the way httpx's aclose returns it to the pool
    fn close(&mut self) -> impl Future<Output = Result<(), KillSwitchClientError>> + Send {
        ready(Ok(()))
    }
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
