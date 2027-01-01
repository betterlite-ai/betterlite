#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::auth_model_lists::credential::CredentialSnapshot;
use betterlite_config::loader::ConfigLoader;
use betterlite_context::resource_config_selection::vector_stores::VectorStoresConfigTag;
use betterlite_core::api::vector_search_execution::config::Params;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_core::api::vector_store_search::service::VectorStoreConfigs as _;
use betterlite_openai::vector_stores::Headers;
use chrono::Utc;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::ServerVectorSearch;
use crate::routes::tests::{empty_config, state_for};

#[rstest]
#[case::environment("", "env", "sk-env")]
#[case::openai("openai_key: sk-openai", "env", "sk-openai")]
#[case::global(
    "api_key: sk-global, openai_key: sk-openai, api_base: 'http://global/v1'",
    "global",
    "sk-global"
)]
#[tokio::test]
async fn vector_search_config(#[case] settings: &str, #[case] host: &str, #[case] key: &str) {
    let lookup = BTreeMap::from([
        ("OPENAI_API_BASE".to_owned(), "http://env/v1".to_owned()),
        ("OPENAI_API_KEY".to_owned(), "sk-env".to_owned()),
    ]);
    let config = ConfigLoader { lookup }
        .load(&format!("litellm_settings: {{{settings}}}"))
        .unwrap();
    let state = state_for(&config);
    let search = ServerVectorSearch::from_state(&state);
    let openai = search
        .configs
        .search_config(VectorStoresConfigTag::OpenAI)
        .unwrap();
    let params = Params::new();
    assert_eq!(
        openai.complete_url(&params).unwrap(),
        format!("http://{host}/v1/vector_stores")
    );
    let headers = openai
        .validate_environment(Headers::new(), &params)
        .unwrap();
    assert_eq!(
        headers.get("Authorization").unwrap().expose_secret(),
        format!("Bearer {key}")
    );
}

#[tokio::test]
async fn vector_search_registry_copy() {
    let state = state_for(&empty_config());
    let search = ServerVectorSearch::from_state(&state);
    assert!(search.registry("vs_a").is_none());
    let live = VectorStoreRegistry {
        stores: serde_json::from_str(r#"[{"vector_store_id":"vs_a"},{"vector_store_id":"vs_b"},{"vector_store_id":"vs_a","litellm_credential_name":"notes"}]"#).unwrap(),
        credentials: Arc::new(CredentialSnapshot::default()),
        clock: Arc::new(Utc::now),
    };
    let clock = Arc::clone(&live.clock);
    let credentials = Arc::clone(&live.credentials);
    let slot = &state.shared.vector_stores.stores;
    *slot.write().unwrap() = Some(live);
    assert!(search.registry("missing").unwrap().stores.is_empty());
    let copy = search.registry("vs_a").unwrap();
    *slot.try_write().unwrap() = None;
    assert!(Arc::ptr_eq(&clock, &copy.clock));
    assert!(Arc::ptr_eq(&credentials, &copy.credentials));
    let [first, second] = copy.stores.as_slice() else {
        panic!("expected both vs_a records")
    };
    assert_eq!(first.vector_store_id.as_deref(), Some("vs_a"));
    assert!(first.litellm_credential_name.is_none());
    assert_eq!(second.vector_store_id.as_deref(), Some("vs_a"));
    assert_eq!(second.litellm_credential_name.as_deref(), Some("notes"));
    assert!(search.registry("vs_a").is_none());
}
