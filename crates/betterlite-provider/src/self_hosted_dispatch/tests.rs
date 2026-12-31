#![cfg(test)]

mod chat;
mod embedding;
mod error;
mod lemonade;
mod ollama_models;
mod section;
mod support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::params::ParameterError;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::{Json, Object};

use super::SelfHosted;
use super::runtime::SelfHostedRuntime;
use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;

#[test]
fn self_hosted_runtime_follows_a_swapped_cost_map() {
    let store = Arc::new(CatalogStore::default());
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let runtime = SelfHostedRuntime::new(&config, BTreeMap::new(), &client, &store).unwrap();
    let mut deployment = Deployment::from_params(
        serde_json::from_str(r#"{"model":"local","api_base":"http://localhost/v1"}"#).unwrap(),
    )
    .unwrap();
    deployment.self_hosted = Some(Arc::new(runtime));
    let operation = Box::new(ChatOperation {
        model: String::from("local"),
        request: ChatRequest::parse(
            br#"{"messages":[{"role":"user","content":"hi"}],"user":"caller"}"#,
        )
        .unwrap(),
        control: ControlOptions::default(),
    });
    let chat = OperationRequest::Chat(operation.clone());
    let stream = OperationRequest::Stream(operation);
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    let prepare = |request| {
        Provider::SelfHosted(SelfHosted::HostedVllm).prepare(request, &deployment, &catalog)
    };
    let rejects_user = |request| {
        matches!(
            prepare(request),
            Err(OperationError::Parameters { source: ParameterError::Unsupported { names, .. } })
                if names == ["user"]
        )
    };
    assert!(
        rejects_user(&chat),
        "the current model rejects user on a chat"
    );
    assert!(
        rejects_user(&stream),
        "the current model rejects user on a stream"
    );
    let live = ModelCatalog::parse(
        br#"{"local":{"litellm_provider":"openai","mode":"chat"}}"#,
        UnknownFields::Reject,
    )
    .unwrap();
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(live))));
    let sent_user = |request| {
        let Ok(PreparedRequest::Chat(prepared) | PreparedRequest::Stream(prepared)) =
            prepare(request)
        else {
            panic!("the chat has an HTTP request");
        };
        let body: Object = serde_json::from_slice(&prepared.http.body).unwrap();
        body.get("user").cloned()
    };
    let caller = Some(Json::Text(String::from("caller")));
    assert_eq!(sent_user(&chat), caller);
    assert_eq!(sent_user(&stream), caller);
}
