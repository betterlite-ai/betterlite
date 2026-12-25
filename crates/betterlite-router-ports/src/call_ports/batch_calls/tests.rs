#![cfg(test)]

use std::sync::{Arc, Mutex};

use betterlite_auth::auth_model_lists::credential::{CredentialEntry, CredentialSnapshot};
use betterlite_error::error::ErrorClass;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::router_batch_calls::{DeploymentCredentials as _, LlmProviderLookup as _};
use betterlite_sdk::router_completion::types::RouterError;

use super::{BatchCredentialsAdapter, LlmProviderAdapter};
use crate::completion_ports::tests::support::{Absent, entry, parts, text};
use crate::proxy_router::router::ProxyRouter;
use crate::router_source::{NoRouter, RouterSource};

type Credentials = Arc<dyn Fn() -> CredentialSnapshot + Send + Sync>;

fn adapter(
    model: &str,
    extra: &[(&str, &str)],
    credentials: Credentials,
) -> BatchCredentialsAdapter {
    let mut row = entry("batches", "dep-a", model);
    for &(name, value) in extra {
        row.litellm_params.insert(String::from(name), text(value));
    }
    let router = ProxyRouter::build(parts(vec![row])).unwrap();
    let source: Arc<dyn RouterSource> = Arc::new(Arc::new(router));
    BatchCredentialsAdapter {
        source,
        credentials,
    }
}

fn shared(key: &str) -> CredentialSnapshot {
    let values = JsonObject::from([(String::from("api_key"), text(key))]);
    CredentialSnapshot::new(vec![CredentialEntry {
        credential_name: String::from("shared"),
        credential_values: values,
    }])
}

#[test]
fn the_deployment_provider_wins_over_the_inferred_one() {
    let declared = [("custom_llm_provider", "openai")];
    let none: Credentials = Arc::new(CredentialSnapshot::default);
    let credentials = adapter("no-such-provider/mystery", &declared, none)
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
    let none: Credentials = Arc::new(CredentialSnapshot::default);
    let credentials = adapter("anthropic/claude-3-haiku-20240307", &[], none)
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
    let none: Credentials = Arc::new(CredentialSnapshot::default);
    let credentials = adapter("openai/gpt-4o", &[], none)
        .credentials_with_provider("absent")
        .unwrap();
    assert_eq!(credentials, None);
}

#[test]
fn a_named_credential_overlays_the_deployment_fields() {
    let named = [("litellm_credential_name", "shared")];
    let stored: Credentials = Arc::new(|| shared("sk-shared"));
    let credentials = adapter("openai/gpt-4o", &named, stored)
        .credentials_with_provider("dep-a")
        .unwrap()
        .unwrap();
    assert_eq!(credentials.get("api_key"), Some(&text("sk-shared")));
    assert_eq!(credentials.get("litellm_credential_name"), None);
    assert_eq!(
        credentials.get("custom_llm_provider"),
        Some(&text("openai"))
    );
}

#[test]
fn a_credential_stored_after_the_adapter_is_built_is_the_one_used() {
    let named = [("litellm_credential_name", "shared")];
    let list = Arc::new(Mutex::new(CredentialSnapshot::default()));
    let live = Arc::clone(&list);
    let stored: Credentials = Arc::new(move || live.lock().unwrap().clone());
    let lookup = adapter("openai/gpt-4o", &named, stored);
    let before = lookup.credentials_with_provider("dep-a").unwrap().unwrap();
    assert_eq!(before.get("api_key"), Some(&text("sk-test")));
    *list.lock().unwrap() = shared("sk-first");
    let first = lookup.credentials_with_provider("dep-a").unwrap().unwrap();
    assert_eq!(first.get("api_key"), Some(&text("sk-first")));
    *list.lock().unwrap() = shared("sk-second");
    let second = lookup.credentials_with_provider("dep-a").unwrap().unwrap();
    assert_eq!(second.get("api_key"), Some(&text("sk-second")));
}

#[test]
fn a_missing_router_answers_the_no_router_error() {
    let lookup = BatchCredentialsAdapter {
        source: Arc::new(Absent),
        credentials: Arc::new(CredentialSnapshot::default),
    };
    let error = lookup.credentials_with_provider("dep-a").unwrap_err();
    assert_eq!(error, RouterError::from(NoRouter));
}

fn providers() -> LlmProviderAdapter {
    let router =
        ProxyRouter::build(parts(vec![entry("batches", "dep-a", "openai/gpt-4o")])).unwrap();
    let source: Arc<dyn RouterSource> = Arc::new(Arc::new(router));
    LlmProviderAdapter { source }
}

#[test]
fn the_provider_lookup_strips_the_provider_prefix() {
    let resolved = providers()
        .get_llm_provider("azure/batch-deployment", None)
        .unwrap();
    assert_eq!(resolved.model, "batch-deployment");
    assert_eq!(resolved.provider.slug(), "azure");
}

#[test]
fn the_provider_lookup_keeps_a_declared_provider() {
    let resolved = providers()
        .get_llm_provider("batch-deployment", Some("azure"))
        .unwrap();
    assert_eq!(resolved.model, "batch-deployment");
    assert_eq!(resolved.provider.slug(), "azure");
}

#[test]
fn the_provider_lookup_refuses_an_unknown_provider_as_a_bad_request() {
    let error = providers()
        .get_llm_provider("no-such-provider/mystery", None)
        .unwrap_err();
    let ErrorClass::BadRequest(details) = error.class else {
        panic!("expected a BadRequestError");
    };
    assert_eq!(
        details.message,
        "LLM Provider NOT provided. Pass in the LLM provider you are trying to call. You passed model=no-such-provider/mystery\n Pass model as E.g. For 'Huggingface' inference endpoints pass in `completion(model='huggingface/starcoder',..)` Learn more: https://docs.litellm.ai/docs/providers"
    );
}

#[test]
fn the_provider_lookup_without_a_router_answers_the_no_router_error() {
    let lookup = LlmProviderAdapter {
        source: Arc::new(Absent),
    };
    let error = lookup.get_llm_provider("azure/batch", None).unwrap_err();
    assert_eq!(error, RouterError::from(NoRouter));
}
