#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::router_batch_calls::DeploymentCredentials as _;
use betterlite_sdk::router_completion::types::RouterError;

use super::BatchCredentialsAdapter;
use crate::completion_ports::tests::support::{Absent, entry, parts, text};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::{NoRouter, RouterSource};

fn adapter(model: &str, extra: &[(&str, &str)]) -> BatchCredentialsAdapter {
    let mut row = entry("batches", "dep-a", model);
    for &(name, value) in extra {
        row.litellm_params.insert(String::from(name), text(value));
    }
    let router = ProxyRouter::build(parts(vec![row])).unwrap();
    let source: Arc<dyn RouterSource> = Arc::new(Arc::new(router));
    BatchCredentialsAdapter {
        source,
        stored: BTreeMap::new(),
    }
}

#[test]
fn the_deployment_provider_wins_over_the_inferred_one() {
    let declared = [("custom_llm_provider", "openai")];
    let credentials = adapter("no-such-provider/mystery", &declared)
        .credentials_with_provider("dep-a")
        .unwrap()
        .unwrap();
    assert_eq!(
        credentials.get("custom_llm_provider"),
        Some(&text("openai"))
    );
    assert_eq!(
        credentials.get("model"),
        Some(&text("no-such-provider/mystery"))
    );
}

#[test]
fn without_a_declared_provider_the_model_prefix_names_it() {
    let credentials = adapter("anthropic/claude-3-haiku-20240307", &[])
        .credentials_with_provider("dep-a")
        .unwrap()
        .unwrap();
    assert_eq!(
        credentials.get("custom_llm_provider"),
        Some(&text("anthropic"))
    );
}

#[test]
fn an_unknown_id_resolves_to_nothing() {
    let credentials = adapter("openai/gpt-4o", &[])
        .credentials_with_provider("absent")
        .unwrap();
    assert_eq!(credentials, None);
}

#[test]
fn a_named_credential_overlays_the_deployment_fields() {
    let named = [("litellm_credential_name", "shared")];
    let mut lookup = adapter("openai/gpt-4o", &named);
    let values = JsonObject::from([(String::from("api_key"), text("sk-shared"))]);
    lookup.stored.insert(String::from("shared"), values);
    let credentials = lookup.credentials_with_provider("dep-a").unwrap().unwrap();
    assert_eq!(credentials.get("api_key"), Some(&text("sk-shared")));
    assert_eq!(
        credentials.get("custom_llm_provider"),
        Some(&text("openai"))
    );
}

#[test]
fn a_missing_router_answers_the_no_router_error() {
    let lookup = BatchCredentialsAdapter {
        source: Arc::new(Absent),
        stored: BTreeMap::new(),
    };
    let error = lookup.credentials_with_provider("dep-a").unwrap_err();
    assert_eq!(error, RouterError::from(NoRouter));
}
