#![cfg(test)]

use std::collections::BTreeSet;
use std::io;
use std::sync::Arc;

use rstest::rstest;

use super::{CatalogProvenance, CatalogSnapshot, CatalogSource, CatalogStore, SourceKind};
use crate::catalog::{BundledCatalog, CatalogError, ModelCatalog, UnknownFields};

const RESERVED_KEYS: [&str; 2] = ["sample_spec", "fallback_generalizations"];

#[rstest]
#[case::local(true, "https://catalog.test/model.json", CatalogSource::Local)]
#[case::remote(
    false,
    "https://catalog.test/model.json",
    CatalogSource::Remote { url: "https://catalog.test/model.json".to_owned() }
)]
fn catalog_refresh_tests_behavior(
    #[case] local: bool,
    #[case] url: &str,
    #[case] expected: CatalogSource,
) {
    assert_eq!(CatalogSource::from_settings(local, url), expected);
}

#[test]
fn a_fresh_provenance_reports_no_load() {
    let provenance = CatalogProvenance::default();
    assert_eq!(provenance.kind, SourceKind::Local);
    assert!(!provenance.is_env_forced);
    assert!(provenance.loaded_at.is_none());
    assert!(provenance.source_revision.is_none());
    assert!(provenance.etag.is_none());
    assert!(provenance.fallback_reason.is_none());
    assert!(provenance.url.is_none());
}

#[test]
fn catalog_store_seeded_from_a_snapshot_answers_it() {
    let snapshot = Arc::new(CatalogSnapshot::default());
    let store = CatalogStore::from(Arc::clone(&snapshot));
    assert!(Arc::ptr_eq(&store.load(), &snapshot));
}

#[test]
fn catalog_store_swap_reaches_every_clone_of_the_store() {
    let store = Arc::new(CatalogStore::default());
    let reader = Arc::clone(&store);
    let before = reader.load();
    let next = Arc::new(CatalogSnapshot::default());
    store.store(Arc::clone(&next));
    assert!(!Arc::ptr_eq(&before, &next));
    assert!(Arc::ptr_eq(&reader.load(), &next));
    assert!(Arc::ptr_eq(&store.load(), &next));
}

#[test]
fn catalog_store_bundled_snapshot_pairs_the_catalog_with_its_raw_map() {
    let provenance = CatalogProvenance {
        kind: SourceKind::Remote,
        url: Some("https://catalog.test/model.json".to_owned()),
        is_env_forced: false,
        fallback_reason: Some("fallback".to_owned()),
        loaded_at: None,
        source_revision: None,
        etag: None,
    };
    let snapshot = CatalogSnapshot::bundled(&mut BundledCatalog::default(), provenance.clone());
    let raw: BTreeSet<&str> = snapshot
        .cost_map
        .entries
        .keys()
        .map(String::as_str)
        .filter(|name| !RESERVED_KEYS.contains(name))
        .collect();
    let catalog: BTreeSet<&str> = snapshot
        .catalog
        .entries
        .keys()
        .map(String::as_str)
        .collect();
    assert!(!catalog.is_empty());
    assert_eq!(raw, catalog);
    assert_eq!(snapshot.provenance, provenance);
}

#[rstest]
#[case::asset_error(|| Err(CatalogError::Asset(io::Error::other("missing asset"))))]
#[case::rejected_field(|| Ok(br#"{"model":{"new_field":true}}"#.to_vec()))]
fn catalog_store_bundled_snapshot_of_a_failed_asset_is_empty_on_both_halves(
    #[case] asset: fn() -> Result<Vec<u8>, CatalogError>,
) {
    let mut bundled = BundledCatalog {
        asset,
        cached: None,
    };
    let snapshot = CatalogSnapshot::bundled(&mut bundled, CatalogProvenance::default());
    assert!(snapshot.catalog.entries.is_empty());
    assert!(snapshot.cost_map.entries.is_empty());
}

#[test]
fn catalog_store_bundled_store_serves_both_halves_of_the_asset() {
    let snapshot = CatalogStore::bundled().load();
    assert!(!snapshot.catalog.entries.is_empty());
    assert!(!snapshot.cost_map.entries.is_empty());
    assert_eq!(snapshot.provenance, CatalogProvenance::default());
}

fn snapshot_of(json: &str) -> Arc<CatalogSnapshot> {
    let catalog = ModelCatalog::parse(json.as_bytes(), UnknownFields::Warn).unwrap();
    Arc::new(CatalogSnapshot::from(Arc::new(catalog)))
}

#[test]
fn model_sets_grow() {
    let first = snapshot_of(
        r#"{"gpt-4o":{"litellm_provider":"openai","mode":"chat"},"ft:gpt-4o":{"litellm_provider":"openai"},"gpt-3.5-turbo-instruct":{"litellm_provider":"text-completion-openai"},"jamba-1.5-mini":{"litellm_provider":"ai21","mode":"chat"},"j2-light":{"litellm_provider":"ai21","mode":"completion"}}"#,
    );
    let store = CatalogStore::from(Arc::clone(&first));
    let seeded = store.model_sets(&first);
    assert!(seeded.openai_chat.contains("gpt-4o"));
    assert!(Arc::ptr_eq(&seeded, &store.model_sets(&store.load())));
    store.store(first);
    assert!(Arc::ptr_eq(&seeded, &store.model_sets(&store.load())));
    store.store(snapshot_of(
        r#"{"gpt-4.1":{"litellm_provider":"openai","mode":"chat"},"jamba-large":{"litellm_provider":"ai21","mode":"chat"}}"#,
    ));
    store.store(snapshot_of(
        r#"{"o3":{"litellm_provider":"openai","mode":"chat"}}"#,
    ));
    let grown = store.model_sets(&store.load());
    assert!(!Arc::ptr_eq(&seeded, &grown));
    let chat: Vec<&str> = grown.openai_chat.iter().map(String::as_str).collect();
    assert_eq!(chat, ["gpt-4.1", "gpt-4o", "o3"]);
    let ai21: Vec<&str> = grown.ai21_chat.iter().map(String::as_str).collect();
    assert_eq!(ai21, ["jamba-1.5-mini", "jamba-large"]);
    assert!(
        grown
            .openai_text_completion
            .contains("gpt-3.5-turbo-instruct")
    );
}

#[test]
fn reload_preserves_an_unread_seed() {
    let seed = snapshot_of(r#"{"jamba":{"litellm_provider":"ai21","mode":"chat"}}"#);
    let store = CatalogStore::from(seed);
    store.store(snapshot_of("{}"));
    let sets = store.model_sets(&store.load());
    assert!(sets.ai21_chat.contains("jamba"));
}
