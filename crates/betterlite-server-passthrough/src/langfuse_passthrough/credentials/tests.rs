#![cfg(test)]

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::PoisonError;

use async_trait::async_trait;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};

use super::CredentialsError;
use super::DEFAULT_LANGFUSE_HOST;
use super::DynamicSettings;
use super::LANGFUSE_HOST_ENV;
use super::PUBLIC_KEY_SECRET;
use super::SECRET_KEY_SECRET;
use super::base_url;
use super::dynamic_settings;
use super::get_credentials;
use crate::langfuse_passthrough::SecretPort;

#[derive(Default)]
struct FakeSecrets {
    values: HashMap<String, Option<String>>,
    failure: Option<String>,
    lookups: Mutex<Vec<String>>,
}

impl FakeSecrets {
    fn with(name: &str, value: Option<&str>) -> Self {
        Self {
            values: HashMap::from([(name.to_owned(), value.map(str::to_owned))]),
            failure: None,
            lookups: Mutex::new(Vec::new()),
        }
    }

    fn lookup_calls(&self) -> Vec<String> {
        self.lookups
            .lock()
            .expect("the secret lookups lock")
            .clone()
    }
}

#[async_trait]
impl SecretPort for FakeSecrets {
    async fn get_secret(&self, name: &str) -> Result<Option<SecretString>, SecretLookupError> {
        self.lookups
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(name.to_owned());
        if let Some(detail) = self.failure.as_deref() {
            return Err(SecretLookupError::EnvironmentVariableMissing {
                name: detail.to_owned(),
            });
        }
        Ok(self
            .values
            .get(name)
            .cloned()
            .flatten()
            .map(SecretString::from))
    }
}

fn environment(name: &str, value: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(name.to_owned(), value.to_owned())])
}

#[test]
fn base_url_uses_a_dynamic_host_before_the_environment() {
    let variables = environment(LANGFUSE_HOST_ENV, "https://env.langfuse");
    assert_eq!(
        base_url(Some("https://dynamic.langfuse"), &variables),
        "https://dynamic.langfuse"
    );
}

#[test]
fn base_url_uses_the_environment_host_without_a_dynamic_host() {
    let variables = environment(LANGFUSE_HOST_ENV, "https://env.langfuse");
    assert_eq!(base_url(None, &variables), "https://env.langfuse");
}

#[test]
fn base_url_uses_the_environment_host_for_an_empty_dynamic_host() {
    let variables = environment(LANGFUSE_HOST_ENV, "https://env.langfuse");
    assert_eq!(base_url(Some(""), &variables), "https://env.langfuse");
}

#[test]
fn base_url_defaults_to_the_cloud_host() {
    let variables = environment("OTHER", "value");
    assert_eq!(base_url(None, &variables), DEFAULT_LANGFUSE_HOST);
}

#[test]
fn base_url_defaults_for_an_empty_environment_value() {
    let variables = environment(LANGFUSE_HOST_ENV, "");
    assert_eq!(base_url(None, &variables), DEFAULT_LANGFUSE_HOST);
}

#[test]
fn dynamic_settings_reads_the_three_langfuse_keys() {
    let variables = IndexMap::from([
        ("langfuse_public_key".to_owned(), SecretString::from("dpk")),
        ("langfuse_secret_key".to_owned(), SecretString::from("dsk")),
        (
            "langfuse_host".to_owned(),
            SecretString::from("https://dynamic.langfuse"),
        ),
        ("other".to_owned(), SecretString::from("ignored")),
    ]);
    let dynamic = dynamic_settings(Some(&variables));
    assert_eq!(
        dynamic.public_key.as_ref().map(ExposeSecret::expose_secret),
        Some("dpk")
    );
    assert_eq!(
        dynamic.secret_key.as_ref().map(ExposeSecret::expose_secret),
        Some("dsk")
    );
    assert_eq!(dynamic.host.as_deref(), Some("https://dynamic.langfuse"));
}

#[test]
fn dynamic_settings_without_vars_reads_nothing() {
    let dynamic = dynamic_settings(None);
    assert!(dynamic.public_key.is_none());
    assert!(dynamic.secret_key.is_none());
    assert!(dynamic.host.is_none());
}

#[tokio::test]
async fn get_credentials_uses_the_dynamic_pair_for_a_dynamic_host() {
    let secrets = FakeSecrets::default();
    let dynamic = DynamicSettings {
        public_key: Some(SecretString::from("dpk")),
        secret_key: Some(SecretString::from("dsk".to_owned())),
        host: Some("https://dynamic.langfuse".to_owned()),
    };
    let credentials = get_credentials(true, &dynamic, &secrets)
        .await
        .expect("the credentials resolve");
    assert_eq!(
        credentials
            .public_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("dpk")
    );
    assert_eq!(
        credentials
            .secret_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("dsk")
    );
    assert!(secrets.lookup_calls().is_empty());
}

#[rstest]
#[case::no_keys(None, None)]
#[case::missing_secret(Some("dpk"), None)]
#[case::missing_public(None, Some("dsk"))]
#[case::empty_public(Some(""), Some("dsk"))]
#[case::empty_secret(Some("dpk"), Some(""))]
#[tokio::test]
async fn get_credentials_requires_both_dynamic_keys_for_a_dynamic_host(
    #[case] public_key: Option<&str>,
    #[case] secret_key: Option<&str>,
) {
    let secrets = FakeSecrets::default();
    let dynamic = DynamicSettings {
        public_key: public_key.map(SecretString::from),
        secret_key: secret_key.map(|key| SecretString::from(key.to_owned())),
        host: Some("https://dynamic.langfuse".to_owned()),
    };
    let error = get_credentials(true, &dynamic, &secrets)
        .await
        .expect_err("the dynamic pair is incomplete");
    assert!(matches!(error, CredentialsError::MissingDynamic));
    assert!(secrets.lookup_calls().is_empty());
}

#[tokio::test]
async fn get_credentials_falls_back_to_the_secret_names() {
    let secrets = FakeSecrets {
        values: HashMap::from([
            (PUBLIC_KEY_SECRET.to_owned(), Some("pk-secret".to_owned())),
            (SECRET_KEY_SECRET.to_owned(), Some("sk-secret".to_owned())),
        ]),
        failure: None,
        lookups: Mutex::new(Vec::new()),
    };
    let credentials = get_credentials(false, &DynamicSettings::default(), &secrets)
        .await
        .expect("the secrets resolve");
    let debug = format!("{credentials:?}");
    assert!(!debug.contains("pk-secret"));
    assert!(!debug.contains("sk-secret"));
    assert_eq!(
        credentials
            .public_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("pk-secret")
    );
    assert_eq!(
        credentials
            .secret_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-secret")
    );
    assert_eq!(
        secrets.lookup_calls(),
        vec![PUBLIC_KEY_SECRET.to_owned(), SECRET_KEY_SECRET.to_owned()]
    );
}

#[tokio::test]
async fn get_credentials_prefers_a_non_empty_dynamic_key() {
    let secrets = FakeSecrets::with(SECRET_KEY_SECRET, Some("sk-secret"));
    let dynamic = DynamicSettings {
        public_key: Some(SecretString::from("dpk")),
        secret_key: Some(SecretString::from(String::new())),
        host: None,
    };
    let credentials = get_credentials(false, &dynamic, &secrets)
        .await
        .expect("the credentials resolve");
    assert_eq!(
        credentials
            .public_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("dpk")
    );
    assert_eq!(
        credentials
            .secret_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("sk-secret")
    );
    assert_eq!(secrets.lookup_calls(), vec![SECRET_KEY_SECRET.to_owned()]);
}

#[tokio::test]
async fn get_credentials_falls_back_for_an_empty_dynamic_public_key() {
    let secrets = FakeSecrets::with(PUBLIC_KEY_SECRET, Some("pk-secret"));
    let dynamic = DynamicSettings {
        public_key: Some(SecretString::from("")),
        secret_key: None,
        host: None,
    };
    let credentials = get_credentials(false, &dynamic, &secrets)
        .await
        .expect("the credentials resolve");
    assert_eq!(
        credentials
            .public_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("pk-secret")
    );
    assert_eq!(
        secrets.lookup_calls(),
        vec![PUBLIC_KEY_SECRET.to_owned(), SECRET_KEY_SECRET.to_owned()]
    );
}

#[tokio::test]
async fn get_credentials_leaves_a_missing_secret_as_none() {
    let secrets = FakeSecrets::default();
    let credentials = get_credentials(false, &DynamicSettings::default(), &secrets)
        .await
        .expect("the credentials resolve");
    assert!(credentials.public_key.is_none());
    assert!(credentials.secret_key.is_none());
}

#[tokio::test]
async fn get_credentials_reports_a_secret_lookup_error() {
    let secrets = FakeSecrets {
        values: HashMap::new(),
        failure: Some("the secret store is down".to_owned()),
        lookups: Mutex::new(Vec::new()),
    };
    let error = get_credentials(false, &DynamicSettings::default(), &secrets)
        .await
        .expect_err("the lookup fails");
    assert!(matches!(error, CredentialsError::Secret(_)));
}
