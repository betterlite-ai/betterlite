#![cfg(test)]

use super::Calls;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_core::operation::chat::{ChatCall as _, ChatFailure};
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_provider::azure_dispatch::call::Composition;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

#[test]
fn stream_probe_is_rejected() {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let calls = Calls {
        client: ProxiedClient::outbound(&Arc::new(policy)).unwrap(),
        composition: Arc::new(Composition::default()),
        anthropic: None,
        catalog: CatalogCapabilities {
            chat_models: BTreeSet::default(),
            text_models: BTreeSet::default(),
        },
    };
    let request =
        ChatRequest::parse(br#"{"model":"gpt-4o-mini","messages":[],"stream":true}"#).unwrap();
    assert!(matches!(
        calls.prepare(&request),
        Err(ChatFailure::Mismatched)
    ));
}
