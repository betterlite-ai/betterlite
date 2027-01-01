use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::source::{CatalogSnapshot, CatalogStore};

use crate::count::messages::message_params;
use crate::count::runtime::runtime_counter;
use crate::count::settings::Settings;
use crate::count::wire::TokenRequestWire;

use super::support;

const CATALOG: &[u8] = br#"{
  "gpt-3.5-turbo-0301": {"litellm_provider": "openai"},
  "gpt-3.5-turbo": {"litellm_provider": "openai"},
  "some-cohere-model": {"litellm_provider": "cohere"}
}"#;

#[test]
fn legacy_accounting_uses_the_old_constants() {
    let catalog = ModelCatalog::parse(CATALOG, UnknownFields::Reject).unwrap();
    let params = message_params("gpt-3.5-turbo-0301", &catalog);
    assert_eq!(params.tokens_per_message, 4);
    assert_eq!(params.tokens_per_name, -1);
}

#[test]
fn every_other_model_uses_three_and_one() {
    let catalog = ModelCatalog::parse(CATALOG, UnknownFields::Reject).unwrap();
    assert_eq!(
        message_params("gpt-3.5-turbo", &catalog).tokens_per_message,
        3
    );
    assert_eq!(
        message_params("some-cohere-model", &catalog).tokens_per_message,
        3
    );
    assert_eq!(message_params("unknown-model", &catalog).tokens_per_name, 1);
}

#[tokio::test]
async fn legacy_accounting_counts_a_named_message() {
    let directory = tempfile::tempdir().unwrap();
    let counter =
        support::counter_with_store(Settings::default(), directory.path(), legacy_store());
    // 4 per message + role(1) + content(2) + name(1) - 1 for the name + 3 reply priming
    assert_eq!(
        support::count_request(&counter, NAMED_REQUEST)
            .await
            .unwrap(),
        10
    );
}

const NAMED_REQUEST: &str = r#"{"model":"gpt-3.5-turbo-0301","messages":[{"role":"user","content":"hello world","name":"bob"}]}"#;
const ENCODING_REQUEST: &str = "{\"model\":\"gpt-4o\",\"text\":\"hello world \u{4e16}\u{754c}\"}";
const ANTHROPIC_REQUEST: &str = r#"{"model":"my-claude","text":"one\ntwo\n\nthree"}"#;

fn legacy_store() -> Arc<CatalogStore> {
    let catalog = Arc::new(ModelCatalog::parse(CATALOG, UnknownFields::Reject).unwrap());
    Arc::new(CatalogStore::from(Arc::new(CatalogSnapshot::from(catalog))))
}

#[tokio::test]
async fn counter_follows_a_swapped_cost_map() {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(CatalogStore::default());
    let counter =
        support::counter_with_store(Settings::default(), directory.path(), Arc::clone(&store));
    // 3 per message + role(1) + content(2) + name(1) + 1 for the name + 3 reply priming
    assert_eq!(
        support::count_request(&counter, NAMED_REQUEST)
            .await
            .unwrap(),
        11
    );
    store.store(legacy_store().load());
    assert_eq!(
        support::count_request(&counter, NAMED_REQUEST)
            .await
            .unwrap(),
        10
    );
    store.store(Arc::default());
    assert_eq!(
        support::count_request(&counter, NAMED_REQUEST)
            .await
            .unwrap(),
        10
    );
}

#[tokio::test]
async fn runtime_counter_follows_a_swapped_cost_map() {
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("")
    .unwrap();
    let client = support::client();
    let store = Arc::new(CatalogStore::default());
    let counter = runtime_counter(&config, &client, &store).unwrap();
    let request = ENCODING_REQUEST;
    assert_eq!(support::count_request(&counter, request).await.unwrap(), 6);
    let data = br#"{"gpt-4o":{"litellm_provider":"openai"}}"#;
    let catalog = Arc::new(ModelCatalog::parse(data, UnknownFields::Reject).unwrap());
    let fixed = runtime_counter(&config, &client, &catalog).unwrap();
    let wire = TokenRequestWire::try_from(request.as_bytes()).unwrap();
    let (total, engine) = counter
        .count_with_engine(&wire.request(None))
        .await
        .unwrap();
    store.store(Arc::new(CatalogSnapshot::from(catalog)));
    let media = counter.texter(&engine);
    assert_eq!(total, 6);
    assert_eq!(
        media.count("hello world \u{4e16}\u{754c}").await.unwrap(),
        total
    );
    assert_eq!(support::count_request(&counter, request).await.unwrap(), 3);
    store.store(Arc::default());
    assert_eq!(support::count_request(&counter, request).await.unwrap(), 3);
    assert_eq!(support::count_request(&fixed, request).await.unwrap(), 3);
}

#[tokio::test]
async fn counter_retains_legacy_accounting_before_its_first_lookup() {
    let directory = tempfile::tempdir().unwrap();
    let store = legacy_store();
    let counter =
        support::counter_with_store(Settings::default(), directory.path(), Arc::clone(&store));
    store.store(Arc::default());
    assert_eq!(
        support::count_request(&counter, NAMED_REQUEST)
            .await
            .unwrap(),
        10
    );
}

#[tokio::test]
async fn counter_after_two_reloads_follows_a_swapped_cost_map() {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(CatalogStore::default());
    let counter =
        support::counter_with_store(Settings::default(), directory.path(), Arc::clone(&store));
    let text = ENCODING_REQUEST;
    let claude = ANTHROPIC_REQUEST;
    assert_eq!(support::count_request(&counter, text).await.unwrap(), 6);
    assert_eq!(support::count_request(&counter, claude).await.unwrap(), 5);
    let data = br#"{
        "gpt-3.5-turbo-0301":{"litellm_provider":"openai"},
        "gpt-4o":{"litellm_provider":"openai"},
        "my-claude":{"litellm_provider":"anthropic"}
    }"#;
    let catalog = Arc::new(ModelCatalog::parse(data, UnknownFields::Reject).unwrap());
    store.store(Arc::new(CatalogSnapshot::from(catalog)));
    store.store(Arc::default());
    assert_eq!(support::count_request(&counter, text).await.unwrap(), 3);
    assert_eq!(support::count_request(&counter, claude).await.unwrap(), 6);
    assert_eq!(
        support::count_request(&counter, NAMED_REQUEST)
            .await
            .unwrap(),
        10
    );
    let reassigned = br#"{"gpt-4o":{"litellm_provider":"mistral"}}"#;
    let replacement = Arc::new(ModelCatalog::parse(reassigned, UnknownFields::Reject).unwrap());
    store.store(Arc::new(CatalogSnapshot::from(replacement)));
    assert_eq!(support::count_request(&counter, text).await.unwrap(), 3);
}

#[tokio::test]
async fn runtime_honors_disabled_huggingface_selection_after_a_swap() {
    let mut config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("litellm_settings: {disable_hf_tokenizer_download: true}")
    .unwrap();
    let store = Arc::new(CatalogStore::default());
    let client = support::client();
    let disabled = runtime_counter(&config, &client, &store).unwrap();
    config
        .sections
        .tokenizer_engines
        .disable_hf_tokenizer_download = false;
    let enabled = runtime_counter(&config, &client, &store).unwrap();
    let data = br#"{"my-claude":{"litellm_provider":"anthropic"}}"#;
    let catalog = Arc::new(ModelCatalog::parse(data, UnknownFields::Reject).unwrap());
    store.store(Arc::new(CatalogSnapshot::from(catalog)));
    let request = ANTHROPIC_REQUEST;
    assert_eq!(support::count_request(&disabled, request).await.unwrap(), 5);
    assert_eq!(support::count_request(&enabled, request).await.unwrap(), 6);
}
