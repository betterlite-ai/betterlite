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
use betterlite_models::lookup::resolve::split_model;
use betterlite_models::params::ParameterError;
use betterlite_models::source::{CatalogSnapshot, CatalogStore};
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;

use super::SelfHosted;
use super::runtime::SelfHostedRuntime;
use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;

#[test]
fn self_hosted_runtime_follows_a_swapped_cost_map() {
    let snapshot = |bytes: &[u8]| {
        let catalog = ModelCatalog::parse(bytes, UnknownFields::Reject).unwrap();
        Arc::new(CatalogSnapshot::from(Arc::new(catalog)))
    };
    let store = Arc::new(CatalogStore::from(snapshot(
        br#"{"local":{"litellm_provider":"ollama","mode":"chat"}}"#,
    )));
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = Arc::new(ProxiedClient::outbound(&Arc::new(policy)).unwrap());
    let runtime = SelfHostedRuntime::new(&config, BTreeMap::new(), &client, &store).unwrap();
    let resolve = || split_model(&runtime.model_cost.load().catalog, "local").provider;
    assert_eq!(resolve().as_deref(), Some("ollama"));
    store.store(snapshot(
        br#"{"local":{"litellm_provider":"hosted_vllm","mode":"chat"}}"#,
    ));
    assert_eq!(resolve().as_deref(), Some("hosted_vllm"));
}

#[test]
fn self_hosted_chat_follows_a_swapped_cost_map() {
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
    for request in [&chat, &stream] {
        let Err(OperationError::Parameters {
            source: ParameterError::Unsupported { names, .. },
        }) = prepare(request)
        else {
            panic!("the current model rejects user");
        };
        assert_eq!(names, ["user"]);
    }
    let live = ModelCatalog::parse(
        br#"{"local":{"litellm_provider":"openai","mode":"chat"}}"#,
        UnknownFields::Reject,
    )
    .unwrap();
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(live))));
    assert!(matches!(prepare(&chat).unwrap(), PreparedRequest::Chat(_)));
    assert!(matches!(
        prepare(&stream).unwrap(),
        PreparedRequest::Stream(_)
    ));
}
