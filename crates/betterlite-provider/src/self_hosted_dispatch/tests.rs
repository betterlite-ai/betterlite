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

fn local_deployment(store: &Arc<CatalogStore>) -> Deployment {
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("{}")
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let runtime = SelfHostedRuntime::new(&config, BTreeMap::new(), &client, store).unwrap();
    let mut deployment = Deployment::from_params(
        serde_json::from_str(r#"{"model":"local","api_base":"http://localhost/v1"}"#).unwrap(),
    )
    .unwrap();
    deployment.self_hosted = Some(Arc::new(runtime));
    deployment
}

fn user_requests() -> [OperationRequest; 2] {
    let operation = Box::new(ChatOperation {
        model: String::from("local"),
        request: ChatRequest::parse(
            br#"{"messages":[{"role":"user","content":"hi"}],"user":"caller"}"#,
        )
        .unwrap(),
        control: ControlOptions::default(),
    });
    [
        OperationRequest::Chat(operation.clone()),
        OperationRequest::Stream(operation),
    ]
}

fn prepare(
    deployment: &Deployment,
    request: &OperationRequest,
) -> Result<PreparedRequest, OperationError> {
    let catalog = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    Provider::SelfHosted(SelfHosted::HostedVllm).prepare(request, deployment, &catalog)
}

fn rejects_user(deployment: &Deployment, request: &OperationRequest) -> bool {
    matches!(
        prepare(deployment, request),
        Err(OperationError::Parameters { source: ParameterError::Unsupported { names, .. } })
            if names == ["user"]
    )
}

fn sent_user(deployment: &Deployment, request: &OperationRequest) -> Option<Json> {
    let Ok(PreparedRequest::Chat(prepared) | PreparedRequest::Stream(prepared)) =
        prepare(deployment, request)
    else {
        panic!("the chat has an HTTP request");
    };
    let body: Object = serde_json::from_slice(&prepared.http.body).unwrap();
    body.get("user").cloned()
}

fn store_catalog(store: &CatalogStore, source: &[u8]) {
    let live = ModelCatalog::parse(source, UnknownFields::Reject).unwrap();
    store.store(Arc::new(CatalogSnapshot::from(Arc::new(live))));
}

#[test]
fn self_hosted_runtime_follows_a_swapped_cost_map() {
    let store = Arc::new(CatalogStore::default());
    let deployment = local_deployment(&store);
    let [chat, stream] = user_requests();
    assert!(
        rejects_user(&deployment, &chat),
        "the current model rejects user on a chat"
    );
    assert!(
        rejects_user(&deployment, &stream),
        "the current model rejects user on a stream"
    );
    store_catalog(
        &store,
        br#"{"local":{"litellm_provider":"openai","mode":"chat"}}"#,
    );
    let caller = Some(Json::Text(String::from("caller")));
    assert_eq!(sent_user(&deployment, &chat), caller);
    assert_eq!(sent_user(&deployment, &stream), caller);
}

// LiteLLM's add_known_models walks the expanded map, so an alias joins the openai chat set beside its entry
#[test]
fn self_hosted_runtime_names_an_alias_of_a_swapped_map() {
    let store = Arc::new(CatalogStore::default());
    let deployment = local_deployment(&store);
    let [chat, _stream] = user_requests();
    store_catalog(
        &store,
        br#"{"local-canonical":{"litellm_provider":"openai","mode":"chat","aliases":["local"]}}"#,
    );
    let caller = Some(Json::Text(String::from("caller")));
    assert_eq!(sent_user(&deployment, &chat), caller);
}
