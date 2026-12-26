#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::settings::JsonValue;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::database_replica::availability::Availability;
use betterlite_db::postgres_store::session::PostgresStore;
use indexmap::IndexMap;

use super::error::UpdateError;
use super::request::UsefulLinkValue;
use super::service::{
    Caller, ModelPublicSettings, PUBLIC_MODEL_GROUPS, PUBLIC_MODEL_GROUPS_LINKS,
    PublicGroupsResponse, PublicSettingsCell, UsefulLinksResponse,
};
use super::store::{DatabaseSettingsStore, DisconnectedStore, SettingsStore, StoreError};

#[derive(Default)]
struct MemoryStore {
    value: Mutex<Option<JsonData>>,
    reads: AtomicUsize,
    writes: AtomicUsize,
    // the module attributes the update sets after its save, as the proxy's override store keeps them
    cell: Mutex<BTreeMap<&'static str, JsonValue>>,
}

impl MemoryStore {
    fn seeded(raw: &str) -> Self {
        let value: JsonData = serde_json::from_str(raw).expect("seed json");
        Self {
            value: Mutex::new(Some(value)),
            reads: AtomicUsize::new(0),
            writes: AtomicUsize::new(0),
            cell: Mutex::default(),
        }
    }

    fn cell(&self, key: &str) -> Option<JsonValue> {
        self.cell.lock().expect("cell lock").get(key).cloned()
    }

    fn reads(&self) -> usize {
        self.reads.load(Ordering::SeqCst)
    }

    fn writes(&self) -> usize {
        self.writes.load(Ordering::SeqCst)
    }

    fn stored(&self) -> Option<JsonData> {
        self.value.lock().expect("store lock").clone()
    }

    fn stored_section(&self) -> BTreeMap<String, JsonData> {
        let JsonData::Object(fields) = self.stored().expect("a saved section") else {
            panic!("the section is not an object");
        };
        fields
    }
}

#[async_trait]
impl SettingsStore for MemoryStore {
    async fn litellm_settings(&self) -> Result<Option<JsonData>, StoreError> {
        self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(self.value.lock().expect("store lock").clone())
    }

    async fn save_litellm_settings(&self, value: JsonData) -> Result<(), StoreError> {
        self.writes.fetch_add(1, Ordering::SeqCst);
        *self.value.lock().expect("store lock") = Some(value);
        Ok(())
    }
}

impl PublicSettingsCell for MemoryStore {
    fn set(&self, key: &'static str, value: JsonValue) {
        self.cell.lock().expect("cell lock").insert(key, value);
    }
}

fn admin() -> Caller {
    Caller {
        user_role: Some(String::from("proxy_admin")),
        user_id: Some(String::from("admin-user")),
    }
}

fn service(store: &Arc<MemoryStore>, store_model_in_db: bool) -> ModelPublicSettings {
    ModelPublicSettings::new(
        Arc::<MemoryStore>::clone(store),
        Arc::<MemoryStore>::clone(store),
        store_model_in_db,
    )
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}

fn groups(values: &[&str]) -> JsonData {
    JsonData::Array(
        values
            .iter()
            .map(|value| JsonData::String((*value).to_owned()))
            .collect(),
    )
}

fn link(raw: &str) -> UsefulLinkValue {
    serde_json::from_str(raw).expect("link json")
}

fn useful_links() -> IndexMap<String, UsefulLinkValue> {
    IndexMap::from([
        (
            String::from("Docs"),
            link(r#""https://docs.example.invalid""#),
        ),
        (
            String::from("Status"),
            link(r#"{"url":"https://status.example.invalid","index":0,"label":"Service status"}"#),
        ),
    ])
}

fn assert_stored_useful_links(store: &MemoryStore) {
    let stored = store.stored_section();
    match stored.get(PUBLIC_MODEL_GROUPS_LINKS) {
        Some(JsonData::Object(entries)) => {
            assert_eq!(
                entries.get("Docs"),
                Some(&JsonData::String(String::from(
                    "https://docs.example.invalid"
                )))
            );
            assert!(matches!(entries.get("Status"), Some(JsonData::Object(_))));
        }
        other => panic!("the links were not stored as an object: {other:?}"),
    }
}

#[tokio::test]
async fn public_groups_update() {
    let store = Arc::new(MemoryStore::seeded(r#"{"num_retries": 2}"#));
    let settings = service(&store, true);
    let response = settings
        .update_public_groups(&admin(), strings(&["gpt-4o", "claude-3"]))
        .await
        .expect("the update succeeds");
    assert_eq!(
        response,
        PublicGroupsResponse {
            message: "Successfully updated public model groups",
            public_model_groups: strings(&["gpt-4o", "claude-3"]),
            updated_by: Some(String::from("admin-user")),
        }
    );
    assert_eq!(
        store.cell(PUBLIC_MODEL_GROUPS),
        Some(serde_json::to_value(strings(&["gpt-4o", "claude-3"])).unwrap()),
        "LiteLLM sets the in-memory value after the save"
    );
    let section = store.stored_section();
    assert_eq!(
        section.get(PUBLIC_MODEL_GROUPS),
        Some(&groups(&["gpt-4o", "claude-3"]))
    );
    assert_eq!(
        section.get("num_retries"),
        Some(&JsonData::Number(serde_json::Number::from(2_u64))),
        "the other litellm_settings entries survive the save"
    );
}

#[tokio::test]
async fn unknown_model_group() {
    let store = Arc::new(MemoryStore::default());
    let settings = service(&store, true);
    // LiteLLM never checks the names against the router, so a group nobody deployed is stored as sent
    let response = settings
        .update_public_groups(&admin(), strings(&["not-a-deployed-model"]))
        .await
        .expect("an unknown name is not an error");
    assert_eq!(
        response.public_model_groups,
        strings(&["not-a-deployed-model"])
    );
    assert_eq!(
        store.stored_section().get(PUBLIC_MODEL_GROUPS),
        Some(&groups(&["not-a-deployed-model"]))
    );
    // an empty list clears the public set and is kept as given
    settings
        .update_public_groups(&admin(), Vec::new())
        .await
        .expect("the empty list is accepted");
    assert_eq!(
        store.stored_section().get(PUBLIC_MODEL_GROUPS),
        Some(&groups(&[]))
    );
}

#[tokio::test]
async fn useful_links_update() {
    let store = Arc::new(MemoryStore::default());
    let settings = service(&store, false);
    let links = useful_links();
    // update_useful_links has no STORE_MODEL_IN_DB guard in LiteLLM, so the flag stays false here
    let response = settings
        .update_useful_links(&admin(), links.clone())
        .await
        .expect("the update succeeds");
    assert_eq!(
        response,
        UsefulLinksResponse {
            message: "Successfully updated useful links",
            useful_links: links.clone(),
            updated_by: Some(String::from("admin-user")),
        }
    );
    assert_eq!(
        store.cell(PUBLIC_MODEL_GROUPS_LINKS),
        Some(serde_json::to_value(&links).unwrap()),
        "LiteLLM sets litellm.public_model_groups_links after the save"
    );
    assert_stored_useful_links(&store);
}

#[tokio::test]
async fn non_admin_denied() {
    let store = Arc::new(MemoryStore::default());
    let settings = service(&store, true);
    let internal_user = Caller {
        user_role: Some(String::from("internal_user")),
        user_id: Some(String::from("plain-user")),
    };
    let denied = settings
        .update_public_groups(&internal_user, strings(&["gpt-4o"]))
        .await
        .expect_err("an internal user may not publish groups");
    assert!(matches!(
        &denied,
        UpdateError::Forbidden { role } if role == "internal_user"
    ));
    assert_eq!(
        denied.to_string(),
        "Only proxy admins can update public model groups. Your role=internal_user"
    );
    assert_eq!(
        store.reads(),
        0,
        "LiteLLM checks the role before any config read"
    );
    assert_eq!(store.writes(), 0);
}

#[tokio::test]
async fn proxy_admin_viewer_is_not_a_proxy_admin() {
    let store = Arc::new(MemoryStore::default());
    let settings = service(&store, true);
    let viewer = Caller {
        user_role: Some(String::from("proxy_admin_viewer")),
        user_id: None,
    };
    let refused = settings
        .update_useful_links(&viewer, IndexMap::new())
        .await
        .expect_err("a viewer may not update links");
    assert!(matches!(
        &refused,
        UpdateError::Forbidden { role } if role == "proxy_admin_viewer"
    ));
}

#[tokio::test]
async fn keyless_caller_is_denied() {
    let store = Arc::new(MemoryStore::default());
    let settings = service(&store, true);
    let keyless = Caller {
        user_role: None,
        user_id: None,
    };
    let anonymous = settings
        .update_public_groups(&keyless, strings(&["gpt-4o"]))
        .await
        .expect_err("a keyless caller may not publish groups");
    assert!(matches!(
        &anonymous,
        UpdateError::Forbidden { role } if role == "None"
    ));
}

#[tokio::test]
async fn link_not_fetched() {
    let store = Arc::new(MemoryStore::default());
    let settings = service(&store, false);
    let unreachable = link(r#""http://127.0.0.1:1/never-fetched""#);
    let not_a_url = link(r#""this is rendered data, not a URL""#);
    let links = IndexMap::from([
        (String::from("Unreachable"), unreachable),
        (String::from("NotAUrl"), not_a_url),
    ]);
    settings
        .update_useful_links(&admin(), links)
        .await
        .expect("a dead URL is stored without being fetched");
    match store.stored_section().get(PUBLIC_MODEL_GROUPS_LINKS) {
        Some(JsonData::Object(entries)) => {
            assert_eq!(
                entries.get("Unreachable"),
                Some(&JsonData::String(String::from(
                    "http://127.0.0.1:1/never-fetched"
                )))
            );
            assert_eq!(
                entries.get("NotAUrl"),
                Some(&JsonData::String(String::from(
                    "this is rendered data, not a URL"
                )))
            );
        }
        other => panic!("the links were not stored as an object: {other:?}"),
    }
}

#[tokio::test]
async fn config_persistence() {
    let store = Arc::new(MemoryStore::seeded(r#"{"num_retries": 2}"#));
    let settings = service(&store, true);
    settings
        .update_public_groups(&admin(), strings(&["gpt-4o"]))
        .await
        .expect("the groups save");
    let links = useful_links();
    settings
        .update_useful_links(&admin(), links.clone())
        .await
        .expect("the links save");
    let section = store.stored_section();
    assert_eq!(
        section.get("num_retries"),
        Some(&JsonData::Number(serde_json::Number::from(2_u64))),
        "the unrelated setting survives both saves"
    );
    assert_eq!(
        section.get(PUBLIC_MODEL_GROUPS),
        Some(&groups(&["gpt-4o"])),
        "the second save keeps the groups the first one wrote"
    );
    assert!(matches!(
        section.get(PUBLIC_MODEL_GROUPS_LINKS),
        Some(JsonData::Object(_))
    ));
    assert_eq!(
        store.cell(PUBLIC_MODEL_GROUPS),
        Some(serde_json::to_value(strings(&["gpt-4o"])).unwrap())
    );
    assert_eq!(
        store.cell(PUBLIC_MODEL_GROUPS_LINKS),
        Some(serde_json::to_value(&links).unwrap())
    );
    assert_eq!(store.writes(), 2);
}

#[tokio::test]
async fn public_groups_need_store_model_in_db() {
    let store = Arc::new(MemoryStore::default());
    let settings = service(&store, false);
    let refused = settings
        .update_public_groups(&admin(), strings(&["gpt-4o"]))
        .await
        .expect_err("the feature is off without STORE_MODEL_IN_DB");
    assert_eq!(
        refused.to_string(),
        "Set `'STORE_MODEL_IN_DB='True'` in your env to enable this feature."
    );
    assert!(matches!(&refused, UpdateError::StoreModelInDbDisabled));
    assert_eq!(
        store.reads(),
        0,
        "the flag is checked before the config read"
    );
    assert_eq!(store.writes(), 0);
}

#[tokio::test]
async fn a_null_section_starts_empty_and_a_scalar_section_fails() {
    let null_store = Arc::new(MemoryStore::seeded("null"));
    let settings = service(&null_store, true);
    settings
        .update_public_groups(&admin(), strings(&["gpt-4o"]))
        .await
        .expect("a null section starts as an empty object");
    assert_eq!(
        null_store.stored_section().get(PUBLIC_MODEL_GROUPS),
        Some(&groups(&["gpt-4o"]))
    );
    let scalar_store = Arc::new(MemoryStore::seeded("[1, 2]"));
    let failing = service(&scalar_store, true);
    let error = failing
        .update_public_groups(&admin(), strings(&["gpt-4o"]))
        .await
        .expect_err("a list is not a settings object");
    assert!(matches!(error, UpdateError::SectionNotObject));
    assert_eq!(scalar_store.writes(), 0);
}

#[tokio::test]
async fn disconnected_store_reports_its_error() {
    let store = DisconnectedStore;
    let read = store
        .litellm_settings()
        .await
        .expect_err("no database can answer the read");
    assert!(matches!(read, StoreError::Disconnected));
    let write = store
        .save_litellm_settings(JsonData::Null)
        .await
        .expect_err("no database can answer the write");
    assert!(matches!(write, StoreError::Disconnected));
}

#[tokio::test]
async fn database_store_reports_a_pool_less_error() {
    let store = DatabaseSettingsStore {
        store: Arc::new(PostgresStore { pool: None }),
        availability: Availability::default(),
    };
    let read = store
        .litellm_settings()
        .await
        .expect_err("the pool is missing");
    assert!(matches!(read, StoreError::Config(_)));
    let write = store
        .save_litellm_settings(JsonData::Null)
        .await
        .expect_err("the pool is missing");
    assert!(matches!(write, StoreError::Config(_)));
}
