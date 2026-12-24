#![cfg(test)]

mod cache;
mod cadence;
mod create;
mod errors;
mod fuzzy;
mod logs;
mod read;
mod roles;
pub(crate) mod support;

use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::sections::auth_user_lookup::DefaultUserParams;
use betterlite_db::budget_permission_rows::JsonData;

use self::support::{Harness, defaults, upsert_request};
use crate::auth_user_lookup::lookup::UserDefaultsSource;

// a stored litellm_settings row replaces the answer between two creates, as the proxy's override store does
struct SwitchedDefaults {
    current: Mutex<Option<DefaultUserParams>>,
}

impl SwitchedDefaults {
    fn switch(&self, next: Option<DefaultUserParams>) {
        *self.current.lock().unwrap_or_else(PoisonError::into_inner) = next;
    }
}

impl UserDefaultsSource for SwitchedDefaults {
    fn defaults(&self) -> Option<DefaultUserParams> {
        self.current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

fn aliased(alias: &str) -> Option<DefaultUserParams> {
    Some(defaults(&[(
        "user_alias",
        JsonData::String(alias.to_owned()),
    )]))
}

fn created_alias(harness: &Harness) -> Option<JsonData> {
    let fields = harness.store.create_fields().unwrap();
    harness.store.calls.lock().unwrap().clear();
    fields.get("user_alias").cloned()
}

#[tokio::test]
async fn defaults_source_is_read_at_each_create() {
    let harness = Harness::default();
    let source = Arc::new(SwitchedDefaults {
        current: Mutex::new(aliased("configured")),
    });
    let shared: Arc<dyn UserDefaultsSource> = Arc::<SwitchedDefaults>::clone(&source);
    let mut lookup = harness.lookup();
    lookup.defaults = Some(shared);
    lookup
        .get_user_object(upsert_request("u1", None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        created_alias(&harness),
        Some(JsonData::String("configured".to_owned()))
    );
    source.switch(aliased("stored"));
    lookup
        .get_user_object(upsert_request("u2", None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        created_alias(&harness),
        Some(JsonData::String("stored".to_owned()))
    );
}

// a source that stops answering defaults leaves the next user with only its id
#[tokio::test]
async fn defaults_source_without_defaults_creates_the_bare_user() {
    let harness = Harness::default();
    let source = Arc::new(SwitchedDefaults {
        current: Mutex::new(aliased("configured")),
    });
    let shared: Arc<dyn UserDefaultsSource> = Arc::<SwitchedDefaults>::clone(&source);
    let mut lookup = harness.lookup();
    lookup.defaults = Some(shared);
    source.switch(None);
    let user = lookup
        .get_user_object(upsert_request("u1", None))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(user.user_id, "u1");
    let fields = harness.store.create_fields().unwrap();
    assert!(!fields.contains_key("user_alias"));
    assert_eq!(
        fields.get("user_id"),
        Some(&JsonData::String("u1".to_owned()))
    );
}
