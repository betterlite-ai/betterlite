#![cfg(test)]

use std::sync::PoisonError;

use betterlite_core::api::vector_store_registry::index::VectorStoreIndexRegistry;
use betterlite_core::api::vector_store_registry::store::VectorStoreRegistry;
use betterlite_openai::api::vector_store_records::records::pydantic::LiteLlmManagedVectorStoreIndex;
use betterlite_openai::api::vector_store_records::records::vector::LiteLlmManagedVectorStore;

use crate::config_boot::test_support::capture_logs;
use crate::db_object_sync::tests::support::{Fixture, fixture, general_settings};

const STORE_LOG: &str = "litellm.proxy.proxy_server.py::ProxyConfig:_init_vector_stores_in_db - ";

fn store(vector_store_id: &str, name: &str) -> LiteLlmManagedVectorStore {
    serde_json::from_str(&format!(
        r#"{{"vector_store_id":"{vector_store_id}","vector_store_name":"{name}","custom_llm_provider":"openai"}}"#
    ))
    .unwrap()
}

fn index(index_name: &str, id: &str) -> LiteLlmManagedVectorStoreIndex {
    serde_json::from_str(&format!(
        r#"{{"id":"{id}","index_name":"{index_name}","litellm_params":{{"vector_store_index":"{index_name}-index","vector_store_name":"docs"}}}}"#
    ))
    .unwrap()
}

fn pair(first: &str, second: &str) -> (String, String) {
    (first.to_owned(), second.to_owned())
}

fn store_names(fixture: &Fixture) -> Option<Vec<(String, String)>> {
    let stores = fixture
        .sync
        .vector_stores
        .stores
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    stores.as_ref().map(|registry| {
        registry
            .stores
            .iter()
            .map(|held| {
                (
                    held.vector_store_id.clone().unwrap_or_default(),
                    held.vector_store_name.clone().unwrap_or_default(),
                )
            })
            .collect()
    })
}

fn index_ids(fixture: &Fixture) -> Option<Vec<(String, String)>> {
    let indexes = fixture
        .sync
        .vector_stores
        .indexes
        .read()
        .unwrap_or_else(PoisonError::into_inner);
    indexes.as_ref().map(|registry| {
        registry
            .indexes
            .iter()
            .map(|held| (held.index_name.clone(), held.id.clone()))
            .collect()
    })
}

fn preset_registries(fixture: &Fixture) {
    let mut created = VectorStoreRegistry::default();
    created.add_store(store("vs-1", "first"));
    *fixture.sync.vector_stores.stores.write().unwrap() = Some(created);
    *fixture.sync.vector_stores.indexes.write().unwrap() = Some(VectorStoreIndexRegistry {
        indexes: vec![index("docs", "old")],
    });
}

#[tokio::test]
async fn vector_db_empty_tables_leave_both_registries_none() {
    let fixture = fixture(&general_settings("{}"));
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    let calls = fixture.calls();
    assert!(calls.contains(&"vector_stores"));
    assert!(calls.contains(&"vector_store_indexes"));
    assert_eq!(store_names(&fixture), None);
    assert_eq!(index_ids(&fixture), None);
}

#[tokio::test]
async fn vector_db_empty_tables_never_clear_an_existing_registry() {
    let fixture = fixture(&general_settings("{}"));
    preset_registries(&fixture);
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert_eq!(store_names(&fixture), Some(vec![pair("vs-1", "first")]));
    assert_eq!(index_ids(&fixture), Some(vec![pair("docs", "old")]));
}

#[tokio::test]
async fn vector_db_rows_create_both_registries() {
    let fixture = fixture(&general_settings("{}"));
    fixture
        .store
        .seed_vector_stores(vec![store("vs-1", "first"), store("vs-1", "again")]);
    fixture
        .store
        .seed_vector_indexes(vec![index("docs", "new"), index("wiki", "other")]);
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert_eq!(
        store_names(&fixture),
        Some(vec![pair("vs-1", "first"), pair("vs-1", "again")])
    );
    assert_eq!(
        index_ids(&fixture),
        Some(vec![pair("docs", "new"), pair("wiki", "other")])
    );
}

#[tokio::test]
async fn vector_db_existing_registry_keeps_a_known_store_and_upserts_an_index() {
    let fixture = fixture(&general_settings("{}"));
    preset_registries(&fixture);
    fixture
        .store
        .seed_vector_stores(vec![store("vs-1", "second"), store("vs-2", "wiki")]);
    fixture
        .store
        .seed_vector_indexes(vec![index("docs", "new"), index("wiki", "other")]);
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert_eq!(
        store_names(&fixture),
        Some(vec![pair("vs-1", "first"), pair("vs-2", "wiki")])
    );
    assert_eq!(
        index_ids(&fixture),
        Some(vec![pair("docs", "new"), pair("wiki", "other")])
    );
}

#[tokio::test]
async fn vector_db_failing_store_read_is_logged_and_the_index_loader_still_runs() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.fail("vector_stores");
    fixture
        .store
        .seed_vector_indexes(vec![index("docs", "new")]);
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert!(
        logs.contents()
            .contains(&format!("{STORE_LOG}vector_stores failed"))
    );
    assert_eq!(store_names(&fixture), None);
    assert_eq!(index_ids(&fixture), Some(vec![pair("docs", "new")]));
    assert!(fixture.calls().contains(&"agents"));
}

#[tokio::test]
async fn vector_db_failing_index_read_logs_the_store_loader_text() {
    let (logs, _guard) = capture_logs();
    let fixture = fixture(&general_settings("{}"));
    fixture.store.fail("vector_store_indexes");
    fixture
        .store
        .seed_vector_stores(vec![store("vs-1", "first")]);
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    let text = logs.contents();
    assert!(text.contains(&format!("{STORE_LOG}vector_store_indexes failed")));
    assert!(!text.contains("_init_vector_store_indexes_in_db"));
    assert_eq!(store_names(&fixture), Some(vec![pair("vs-1", "first")]));
    assert_eq!(index_ids(&fixture), None);
    assert!(fixture.calls().contains(&"agents"));
}

#[tokio::test]
async fn vector_db_closed_gates_load_nothing() {
    let fixture = fixture(&general_settings(
        r#"{"supported_db_objects": ["policies"]}"#,
    ));
    fixture
        .store
        .seed_vector_stores(vec![store("vs-1", "first")]);
    fixture
        .store
        .seed_vector_indexes(vec![index("docs", "new")]);
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    let calls = fixture.calls();
    assert!(!calls.contains(&"vector_stores"));
    assert!(!calls.contains(&"vector_store_indexes"));
    assert_eq!(store_names(&fixture), None);
    assert_eq!(index_ids(&fixture), None);
}

#[tokio::test]
async fn vector_db_each_gate_opens_only_its_own_loader() {
    let fixture = fixture(&general_settings(
        r#"{"supported_db_objects": ["vector_store_indexes"]}"#,
    ));
    fixture
        .store
        .seed_vector_stores(vec![store("vs-1", "first")]);
    fixture
        .store
        .seed_vector_indexes(vec![index("docs", "new")]);
    fixture.sync.sync_non_llm_objects(&fixture.store).await;
    assert_eq!(
        fixture.calls(),
        vec!["vector_store_indexes", "config_param"]
    );
    assert_eq!(store_names(&fixture), None);
    assert_eq!(index_ids(&fixture), Some(vec![pair("docs", "new")]));
}
