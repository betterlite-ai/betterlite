use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_openai::chat::response::ChatResponse;
use betterlite_vertex::gemma_call::error::FailureStatus as _;
use betterlite_vertex::gemma_envelope::response::SingleResponseStreamFactory as _;
use url::Url;

use super::{GemmaFactory, GemmaPostFailure};

fn response() -> ChatResponse {
    serde_json::from_str(
        r#"{"id":"chatcmpl-gemma","object":"chat.completion","created":1,"model":"gemma-3-12b-it","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#,
    )
    .expect("a valid chat reply")
}

#[tokio::test]
async fn gemma_factory_turns_a_reply_into_a_stream() {
    let mut stream = GemmaFactory
        .wrap_single_response(&response())
        .expect("a reply can become a stream");
    let chunk = stream
        .next()
        .await
        .expect("the stream reads")
        .expect("the reply makes a chunk");
    assert!(matches!(chunk, Json::Object(_)));
}

#[test]
fn timeout_status_is_408_and_local_failures_are_unclassified() {
    let policy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new())
            .expect("the empty proxy policy resolves"),
    );
    let client = ProxiedClient::outbound(&policy).expect("the client builds");
    let error = client
        .client
        .get("http://[::1")
        .build()
        .expect_err("the invalid URL creates a reqwest error");
    let timeout = GemmaPostFailure::Transport(TransportError::Deadline(error));
    assert_eq!(timeout.status_code(), Some(408));
    let invalid_url = GemmaPostFailure::Url(Url::parse("::").expect_err("an invalid URL"));
    assert_eq!(invalid_url.status_code(), None);
}
