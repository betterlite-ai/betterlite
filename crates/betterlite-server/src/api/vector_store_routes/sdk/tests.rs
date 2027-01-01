#![cfg(test)]

use std::error::Error;
use std::mem::discriminant;

use betterlite_config::sections::settings::JsonValue;
use tokio::task::JoinSet;

use super::{Action, Arguments};
use crate::api::vector_search_routes::registry::Stores;
use crate::routes::tests::{empty_config, state_for};

fn assert_same<E>(error: &(dyn Error + 'static), expected: &E)
where
    E: Error + 'static,
{
    let kept = error.downcast_ref::<E>().unwrap();
    assert_eq!(discriminant(kept), discriminant(expected));
    assert_eq!(kept.to_string(), expected.to_string());
}

#[tokio::test]
async fn credential_error_keeps_source() {
    let mut loading = JoinSet::new();
    loading.spawn_blocking(empty_config);
    let config = loading.join_next().await.unwrap().unwrap();
    let stores = Stores::new(&state_for(&config), None).unwrap();
    let mut fields = serde_json::from_str(r#"{"litellm_credential_name":false}"#).unwrap();
    let expected = stores.credentials.fill_missing(&mut fields).unwrap_err();
    let arguments = JsonValue::Object(fields);
    let Err(error) = Arguments::bind(&stores, Action::Update, arguments) else {
        panic!("a credential name must be a string");
    };
    assert_same(&error, &expected);
}
