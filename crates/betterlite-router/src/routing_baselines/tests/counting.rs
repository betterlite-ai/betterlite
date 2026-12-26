use std::future::{Future, ready};
use std::sync::Mutex;
use std::time::Duration;

use betterlite_anthropic::cache_prediction_targets::counting::PromptTokenCounter;
use betterlite_anthropic::cache_prediction_targets::messages_url::MessagesUrl;
use betterlite_anthropic::count_tokens::handler::{
    AnthropicCountTokensHandler, CountTokensTransport,
};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use http::HeaderMap;
use secrecy::SecretString;

use super::support::{PLAIN_BODY, json};
use crate::routing_baselines::collector::TokenCounter as _;

struct FixedCountTransport;

impl CountTokensTransport for FixedCountTransport {
    fn send(
        &self,
        _request: OutboundRequest,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        ready(Ok(UpstreamResponse {
            status: 200,
            headers: HeaderMap::new(),
            body: br#"{"input_tokens":7}"#.to_vec(),
        }))
    }
}

struct RecordingMessagesUrl(Mutex<Vec<Option<String>>>);

impl MessagesUrl for RecordingMessagesUrl {
    fn messages_url(&self, api_base: Option<&str>) -> String {
        self.0
            .lock()
            .expect("the recorded bases lock")
            .push(api_base.map(str::to_owned));
        "https://recorded.example".to_owned()
    }
}

#[tokio::test]
async fn prompt_token_counter_passes_the_deployment_api_base() {
    let handler = AnthropicCountTokensHandler {
        transport: FixedCountTransport,
        request_timeout: Duration::from_secs(15),
        beta_version: "test-beta".to_owned(),
    };
    let messages_url = RecordingMessagesUrl(Mutex::new(Vec::new()));
    let counter = PromptTokenCounter {
        handler: &handler,
        messages_url: &messages_url,
    };
    let key = SecretString::from("test-selected");
    let body = json(PLAIN_BODY);
    let count = counter
        .count("claude-opus-5", &key, &body, "https://proxy.example")
        .await;
    assert_eq!(count, Some(7));
    let calls = messages_url.0.lock().expect("the recorded bases lock");
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls.first().and_then(|base| base.as_deref()),
        Some("https://proxy.example")
    );
}
