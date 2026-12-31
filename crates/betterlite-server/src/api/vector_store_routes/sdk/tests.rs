#![cfg(test)]

use std::error::Error;
use std::mem::discriminant;

use super::{Arguments, BindingError};
use crate::api::vector_search_routes::registry::Stores;
use crate::routes::tests::{empty_config, state_for};

fn assert_source<E: Error + 'static>(error: &BindingError, expected: &E) {
    let cause = error.source().unwrap().downcast_ref::<E>().unwrap();
    assert_eq!(discriminant(cause), discriminant(expected));
}

#[tokio::test]
async fn credential_error_keeps_source() {
    let stores = Stores::new(&state_for(&empty_config()), None).unwrap();
    let mut fields = serde_json::from_str(r#"{"litellm_credential_name":false}"#).unwrap();
    let expected = stores.credentials.fill_missing(&mut fields).unwrap_err();
    let Err(error) = Arguments::bind(&stores, fields) else {
        panic!("a credential name must be a string");
    };
    assert_source(&error, &expected);
}
