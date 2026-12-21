#![cfg(test)]

use std::collections::BTreeMap;
use std::future::Future as _;
use std::future::ready;
use std::io;
use std::task::{Context, Poll, Waker};

use betterlite_pyhost::json_values::{JsonObject, JsonValue};
use secrecy::SecretString;

use super::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
    CustomSecretManagerName, CustomSecretOperation, CustomSecretWrite, CustomValue,
};

struct ReadsOnly {
    name: String,
}

impl CustomSecretManager for ReadsOnly {
    fn secret_manager_name(&self) -> &str {
        &self.name
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        _: &'borrowed str,
        _: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        Box::pin(ready(Ok(None)))
    }

    fn sync_read_secret(
        &self,
        _: &str,
        _: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        Ok(None)
    }
}

#[test]
fn custom_interface_behaviors() {
    manager_name_defaults_are_preserved();
    read_methods_are_required_and_callable();
    unsupported_writes_and_deletes_are_reported();
    custom_scalars_convert_to_json();
    custom_numbers_convert_to_json();
    custom_arrays_convert_to_json();
    custom_objects_convert_to_json();
    host_call_failures_keep_their_operation();
}

fn custom_scalars_convert_to_json() {
    assert_eq!(JsonValue::from(&CustomValue::Null), JsonValue::Null);
    assert_eq!(
        JsonValue::from(&CustomValue::Bool(true)),
        JsonValue::Bool(true)
    );
    assert_eq!(
        JsonValue::from(&CustomValue::Integer(-3)),
        JsonValue::from(-3_i64)
    );
    assert_eq!(
        JsonValue::from(&CustomValue::String("value".to_owned())),
        JsonValue::String("value".to_owned())
    );
}

fn custom_numbers_convert_to_json() {
    assert_eq!(
        JsonValue::from(&CustomValue::Number("42".to_owned())),
        JsonValue::from(42_i64)
    );
    assert_eq!(
        JsonValue::from(&CustomValue::Number("1.5".to_owned())).as_f64(),
        Some(1.5_f64)
    );
    assert_eq!(
        JsonValue::from(&CustomValue::Number("not-a-number".to_owned())),
        JsonValue::String("not-a-number".to_owned())
    );
}

fn custom_arrays_convert_to_json() {
    let array = CustomValue::Array(vec![
        CustomValue::String("entry".to_owned()),
        CustomValue::Array(vec![CustomValue::Bool(false)]),
    ]);
    assert_eq!(
        JsonValue::from(&array),
        JsonValue::Array(vec![
            JsonValue::String("entry".to_owned()),
            JsonValue::Array(vec![JsonValue::Bool(false)]),
        ])
    );
}

fn custom_objects_convert_to_json() {
    let object = CustomValue::Object(BTreeMap::from([
        ("count".to_owned(), CustomValue::Integer(7)),
        ("flag".to_owned(), CustomValue::Bool(true)),
        ("inner".to_owned(), CustomValue::Object(BTreeMap::new())),
        ("none".to_owned(), CustomValue::Null),
    ]));
    let converted = JsonValue::from(&object);
    assert_eq!(
        converted,
        JsonValue::Object(
            [
                ("count".to_owned(), JsonValue::from(7_i64)),
                ("flag".to_owned(), JsonValue::Bool(true)),
                ("inner".to_owned(), JsonValue::Object(JsonObject::new())),
                ("none".to_owned(), JsonValue::Null),
            ]
            .into_iter()
            .collect()
        )
    );
}

fn host_call_failures_keep_their_operation() {
    let error = CustomSecretError::Host {
        operation: CustomSecretOperation::AsyncRead,
        source: io::Error::other("deadline elapsed"),
    };
    assert!(matches!(
        error,
        CustomSecretError::Host {
            operation: CustomSecretOperation::AsyncRead,
            ..
        }
    ));
    assert!(error.to_string().contains("host call failed"));
}

fn manager_name_defaults_are_preserved() {
    assert_eq!(
        CustomSecretManagerName::from(None).0,
        "custom_secret_manager"
    );
    assert_eq!(CustomSecretManagerName::from(Some("vault")).0, "vault");
}

fn read_methods_are_required_and_callable() {
    let manager = ReadsOnly {
        name: "custom_secret_manager".to_owned(),
    };
    assert_eq!(manager.secret_manager_name(), "custom_secret_manager");
    assert!(
        manager
            .sync_read_secret("missing", None)
            .expect("read should work")
            .is_none()
    );
    let mut context = Context::from_waker(Waker::noop());
    let mut read = manager.async_read_secret("missing", None);
    assert!(matches!(
        read.as_mut().poll(&mut context),
        Poll::Ready(Ok(None))
    ));
}

fn unsupported_writes_and_deletes_are_reported() {
    let manager = ReadsOnly {
        name: "custom_secret_manager".to_owned(),
    };
    let mut context = Context::from_waker(Waker::noop());
    let secret_value = SecretString::from("value");
    let mut write = manager.async_write_secret(CustomSecretWrite {
        secret_name: "name",
        secret_value: &secret_value,
        description: None,
        optional_params: None,
        tags: None,
    });
    let Poll::Ready(Err(write_error)) = write.as_mut().poll(&mut context) else {
        panic!("optional write should fail immediately");
    };
    assert!(matches!(
        write_error,
        CustomSecretError::NotImplemented { .. }
    ));
    let mut delete = manager.async_delete_secret("name", None, None);
    let Poll::Ready(Err(delete_error)) = delete.as_mut().poll(&mut context) else {
        panic!("optional delete should fail immediately");
    };
    assert!(matches!(
        delete_error,
        CustomSecretError::NotImplemented { .. }
    ));
}
