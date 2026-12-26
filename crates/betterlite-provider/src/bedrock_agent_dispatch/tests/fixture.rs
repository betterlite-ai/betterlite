#![cfg(test)]

use super::super::{BedrockAgentResult, DispatchError, Surface, Transport, dispatch};
use crate::bedrock_dispatch::tests::execution::deployment;
use crate::operation::ChatOperation;
use crate::prepared::deployment::Deployment;
use async_trait::async_trait;
use betterlite_bedrock::agentcore_stream::{
    StreamLogger, StreamPostCall,
    transport::{HandlerKind, PostRequest, StreamHandler, StreamHead},
};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::chat::ChatRequest;
use futures_util::{StreamExt as _, stream};
use http::{HeaderMap, HeaderValue, header::CONTENT_TYPE};
use std::sync::{Arc, Mutex};

pub(super) struct Fixture {
    pub(super) status: u16,
    pub(super) sent: Mutex<Option<PostRequest>>,
    pub(super) media: &'static str,
    pub(super) bytes: Vec<u8>,
}
#[async_trait]
impl StreamHandler for Fixture {
    fn kind(&self) -> HandlerKind {
        HandlerKind::Async
    }
    async fn post(&self, request: PostRequest) -> Result<StreamHead, TransportError> {
        assert!(self.sent.lock().unwrap().replace(request).is_none());
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static(self.media));
        let parts: Vec<_> = self.bytes.chunks(7).map(|part| Ok(part.to_vec())).collect();
        Ok(StreamHead {
            status: self.status,
            headers,
            chunks: stream::iter(parts).boxed(),
        })
    }
}
impl StreamLogger for Fixture {
    fn post_call(&self, call: StreamPostCall<'_>) {
        assert_eq!(call.original_response, "first stream response received");
    }
}
pub(super) fn inputs(model: &str) -> Deployment {
    let mut settings = deployment();
    model.clone_into(&mut settings.model);
    settings.api_base.clear();
    settings
}

pub(super) fn authorization(request: &PostRequest) -> &str {
    request
        .headers
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap()
}

pub(super) async fn send(
    settings: &Deployment,
    source: &str,
    surface: Surface,
    media: &'static str,
    bytes: Vec<u8>,
) -> (
    Option<PostRequest>,
    Result<BedrockAgentResult, DispatchError>,
) {
    let reply = Fixture {
        status: 200,
        sent: Mutex::new(None),
        media,
        bytes,
    };
    send_reply(settings, source, surface, reply).await
}

pub(super) async fn send_reply(
    settings: &Deployment,
    source: &str,
    surface: Surface,
    reply: Fixture,
) -> (
    Option<PostRequest>,
    Result<BedrockAgentResult, DispatchError>,
) {
    let request = serde_json::from_str::<ChatRequest>(source).unwrap();
    let chat = ChatOperation {
        model: settings.model.clone(),
        request,
        control: ControlOptions::default(),
    };
    let fixture = Arc::new(reply);
    let handler = Arc::clone(&fixture);
    let transport = Transport {
        handler,
        logger: fixture.as_ref(),
    };
    let result = dispatch(chat, surface, settings, transport).await;
    let sent = fixture.sent.lock().unwrap().take();
    (sent, result)
}
