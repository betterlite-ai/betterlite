use std::future::ready;
use std::sync::Arc;

use secrecy::SecretString;

use crate::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
};
use crate::secret_read_dispatch::error::SecretDispatchError;
use crate::secret_read_dispatch::get_secret_from_manager;
use crate::secret_read_dispatch::settings::SecretManagerSettings;
use crate::secret_types::KeyManagementSystem;

use super::support::{
    assert_secret, custom_client, custom_failing_fake, custom_fake, custom_optional_params,
    empty_environment, google_secrets_client, google_secrets_fake,
};

#[tokio::test]
async fn custom_receives_the_optional_params_from_settings() {
    let fake = custom_fake(Some("custom-value"));
    let client = custom_client(&fake);
    let settings = SecretManagerSettings {
        primary_secret_name: None,
        optional_params: custom_optional_params(),
    };
    let result = get_secret_from_manager(
        &client,
        Some(KeyManagementSystem::Custom),
        "db",
        Some(&settings),
        &empty_environment(),
    )
    .await;
    assert_secret(result, "custom-value");
    assert_eq!(
        fake.calls(),
        [("db".to_owned(), Some(custom_optional_params()))]
    );
}

#[tokio::test]
async fn custom_without_settings_passes_no_params() {
    let fake = custom_fake(Some("custom-value"));
    let client = custom_client(&fake);
    let result = get_secret_from_manager(
        &client,
        Some(KeyManagementSystem::Custom),
        "db",
        None,
        &empty_environment(),
    )
    .await;
    assert_secret(result, "custom-value");
    assert_eq!(
        fake.calls(),
        [("db".to_owned(), Option::<CustomParams>::None)]
    );
}

#[tokio::test]
async fn custom_wrong_client_type_names_the_client() {
    let client = google_secrets_client(&google_secrets_fake(Some("value")));
    let result = get_secret_from_manager(
        &client,
        Some(KeyManagementSystem::Custom),
        "db",
        None,
        &empty_environment(),
    )
    .await;
    let Err(error) = result else {
        panic!("a foreign client should be rejected");
    };
    assert!(error.to_string().contains("got GoogleSecretManager"));
    assert!(matches!(
        error,
        SecretDispatchError::CustomWrongClient {
            actual: "GoogleSecretManager"
        }
    ));
}

#[tokio::test]
async fn custom_client_failure_propagates() {
    let client = custom_client(&custom_failing_fake());
    let result = get_secret_from_manager(
        &client,
        Some(KeyManagementSystem::Custom),
        "db",
        None,
        &empty_environment(),
    )
    .await;
    assert!(matches!(result, Err(SecretDispatchError::Custom(_))));
}

struct CallbackManager {
    on_read: fn(),
}

impl CustomSecretManager for CallbackManager {
    fn secret_manager_name(&self) -> &'static str {
        "callback"
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        _secret_name: &'borrowed str,
        _optional_params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        Box::pin(ready(Ok(None)))
    }

    fn sync_read_secret(
        &self,
        _secret_name: &str,
        _optional_params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        (self.on_read)();
        Ok(None)
    }
}

#[tokio::test]
async fn custom_read_task_failure_is_an_error() {
    let client = custom_client(&Arc::new(CallbackManager {
        on_read: || panic!("the user's sync_read_secret panicked"),
    }));
    let result = get_secret_from_manager(
        &client,
        Some(KeyManagementSystem::Custom),
        "db",
        None,
        &empty_environment(),
    )
    .await;
    let Err(error) = result else {
        panic!("a panicking read should be an error");
    };
    assert_eq!(
        error.to_string(),
        "the custom secret manager read task failed"
    );
    assert!(matches!(error, SecretDispatchError::CustomTask(source) if source.is_panic()));
}
