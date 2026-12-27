#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use http::HeaderMap;

use super::{catalog, chat_operation, deployment, embedding_operation};
use crate::compatible_providers::Compatible;
use crate::operation::{OperationRequest, OperationResult};
use crate::prepared::{PreparedRequest, Upstream};
use crate::provider::Adapter as _;

fn mock_client() -> ProxiedClient {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap());
    let mut client = ProxiedClient::outbound(&policy).unwrap();
    client.network_mock = true;
    client
}

#[tokio::test]
async fn a_listed_host_executes_its_own_chat_binding() {
    let mut selected = deployment(
        "litellm_settings:\n  maritalk_key: fixture-maritalk\n",
        &[],
        r#"{"model":"sabia","api_base":"https://mock.test/v1"}"#,
    );
    let adapter = Compatible::from_slug("maritalk").unwrap();
    let operation = OperationRequest::Chat(Box::new(chat_operation(
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
    )));
    // the maritalk_key the arm sends is read by the credential step, as the route runs it
    adapter
        .credentials(&operation, &mut selected)
        .await
        .unwrap();
    let prepared = adapter.prepare(&operation, &selected, &catalog()).unwrap();
    assert!(matches!(&prepared, PreparedRequest::Chat(_)));
    let upstream = adapter
        .execute(&mock_client(), &prepared, &selected)
        .await
        .unwrap();
    assert!(matches!(&upstream, Upstream::Buffered(_)));
    let result = adapter.decode(&prepared, upstream).unwrap();
    assert!(matches!(&result, OperationResult::Chat(_)));
}

#[tokio::test]
async fn a_fallback_binding_executes_and_decodes_through_the_compatible_path() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"glm-embed","api_base":"https://zai.test/v1","api_key":"zai-key"}"#,
    );
    let adapter = Compatible::from_slug("zai").unwrap();
    let operation = OperationRequest::Embedding(Box::new(embedding_operation(
        &selected,
        r#"{"model":"alias","input":"hello"}"#,
    )));
    let prepared = adapter.prepare(&operation, &selected, &catalog()).unwrap();
    assert!(matches!(&prepared, PreparedRequest::Compatible(_)));
    let upstream = adapter
        .execute(&mock_client(), &prepared, &selected)
        .await
        .unwrap();
    assert!(matches!(&upstream, Upstream::Buffered(_)));
    let response = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: br#"{"object":"list","data":[{"object":"embedding","embedding":[0.1,0.2],"index":0}],"model":"upstream","usage":{"prompt_tokens":1,"total_tokens":1}}"#.to_vec(),
    };
    let result = adapter
        .decode(&prepared, Upstream::Buffered(response))
        .unwrap();
    assert!(matches!(&result, OperationResult::Embedding(_)));
}
