#![cfg(test)]

use super::super::{
    CompatibleRequest,
    bytez::{BytezContext, stream},
};
use crate::bytez_stream_call::{
    BytezStreamCall,
    transport::{BytezStreamTransport, ClientError, StreamHead},
};
use async_trait::async_trait;
use betterlite_config::sections::compatible_provider_settings::Settings;
use betterlite_http::{client_kind::ClientKind, proxy::outbound::OutboundRequest};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::bytez_wire::{messages::RawMessage, request::request_body};
use betterlite_prompts::arguments::json::Object;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use futures_util::stream as futures_stream;
use http::HeaderMap;
use secrecy::SecretString;
use std::sync::Arc;

struct Port;
#[async_trait]
impl BytezStreamTransport for Port {
    fn kind(&self) -> ClientKind {
        ClientKind::Asynchronous
    }
    async fn open(&self, request: OutboundRequest) -> Result<StreamHead, ClientError> {
        assert_eq!(
            request.url.as_str(),
            "https://api.bytez.com/models/v2/org/model"
        );
        assert_eq!(
            request.headers.get("authorization").unwrap(),
            "Key fixture-key"
        );
        assert!(request.headers.get("authorization").unwrap().is_sensitive());
        Ok(StreamHead {
            status: 200,
            chunks: Box::pin(futures_stream::empty()),
        })
    }
}

#[tokio::test]
async fn bytez_dispatch_selects_custom_stream() {
    let messages: Vec<RawMessage> =
        serde_json::from_str(r#"[{"role":"user","content":"hi"}]"#).unwrap();
    let optional = Object::new();
    let settings = Settings::default();
    let key = SecretString::from(String::from("fixture-key"));
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let context = BytezContext {
        messages: &messages,
        optional_params: &optional,
        api_key: Some(&key),
        settings: &settings,
        drop_params: false,
    };
    let call = BytezStreamCall {
        model: String::from("org/model"),
        provider: String::new(),
        url: String::new(),
        headers: HeaderMap::new(),
        body: request_body(&messages, &optional).unwrap(),
        kind: ClientKind::Asynchronous,
        supplied: Some(Arc::new(Port)),
        default_client: Arc::new(Port),
        repeated_chunk_limit: 100,
        redactor: &redactor,
    };
    let result = stream(
        CompatibleRequest {
            provider: ProviderId::Bytez,
        },
        call,
        &context,
    )
    .await;
    drop(result.unwrap());
}
