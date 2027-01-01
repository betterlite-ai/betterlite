#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::Instant;

use super::LiveSecrets;
use super::error::SecretTextError;
use super::fake::{RecordingReader, live_with_reader};
use crate::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretFuture, CustomSecretManager,
};
use crate::secret_lookup::error::SecretLookupError;
use crate::secret_lookup::manager::ManagerState;
use crate::secret_lookup::{SecretLookup, SecretValue};
use crate::secret_read_dispatch::SecretManagerClient;
use crate::secret_read_dispatch::settings::SecretManagerSettings;
use crate::secret_types::{KeyManagementSystem, SecretAccessMode};

const CIRCLE_NAME: &str = "oidc/circleci/audience";

fn environment(pairs: &[(&str, &str)]) -> Arc<AsyncMutex<BTreeMap<String, String>>> {
    let entries: BTreeMap<String, String> = pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    Arc::new(AsyncMutex::new(entries))
}

fn environment_only(pairs: &[(&str, &str)]) -> LiveSecrets {
    LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: environment(pairs),
    }
}

fn reader(pairs: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording.answers.lock().unwrap().extend(
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    Arc::new(recording)
}

fn reads(recording: &RecordingReader) -> Vec<String> {
    recording.reads.lock().unwrap().clone()
}

async fn text(live: &LiveSecrets, name: &str) -> String {
    live.secret_str(name)
        .await
        .unwrap()
        .expect("a set text")
        .expose_secret()
        .to_owned()
}

#[tokio::test]
async fn live_set_name_answers_its_text() {
    let live = environment_only(&[("ORACLE_TEXT", "value")]);
    let snapshot = live.environment.lock().await.clone();
    assert!(matches!(
        live.lookup.get_secret(&snapshot, "ORACLE_TEXT", None).await.unwrap(),
        Some(SecretValue::Text(found)) if found.expose_secret() == "value"
    ));
    assert_eq!(text(&live, "ORACLE_TEXT").await, "value");
    let slot = live.secret_text("ORACLE_TEXT").await.unwrap().unwrap();
    assert_eq!(slot.expose_secret(), "value");
    let written = live.secret_if_text("ORACLE_TEXT").await.unwrap();
    assert_eq!(written.as_deref(), Some("value"));
}

#[tokio::test]
async fn live_empty_text_is_unset_except_for_the_text_check() {
    let live = environment_only(&[("ORACLE_EMPTY", "")]);
    assert!(live.secret_str("ORACLE_EMPTY").await.unwrap().is_none());
    assert!(live.secret_text("ORACLE_EMPTY").await.unwrap().is_none());
    let written = live.secret_if_text("ORACLE_EMPTY").await.unwrap();
    assert_eq!(written.as_deref(), Some(""));
}

#[tokio::test]
async fn live_boolean_text_reads_per_reader() {
    let live = environment_only(&[("ORACLE_FLAG", "true")]);
    let snapshot = live.environment.lock().await.clone();
    assert!(matches!(
        live.lookup
            .get_secret(&snapshot, "ORACLE_FLAG", None)
            .await
            .unwrap(),
        Some(SecretValue::Bool(true))
    ));
    assert!(live.secret_str("ORACLE_FLAG").await.unwrap().is_none());
    assert_eq!(live.secret_bool("ORACLE_FLAG").await.unwrap(), Some(true));
    let refused = live.secret_text("ORACLE_FLAG").await.unwrap_err();
    assert!(matches!(refused, SecretTextError::NotText { name } if name == "ORACLE_FLAG"));
    assert!(live.secret_if_text("ORACLE_FLAG").await.unwrap().is_none());
}

#[tokio::test]
async fn live_unset_name_is_none_for_every_reader() {
    let live = environment_only(&[]);
    let snapshot = live.environment.lock().await.clone();
    assert!(
        live.lookup
            .get_secret(&snapshot, "ORACLE_UNSET", None)
            .await
            .unwrap()
            .is_none()
    );
    assert!(live.secret_str("ORACLE_UNSET").await.unwrap().is_none());
    assert!(live.secret_bool("ORACLE_UNSET").await.unwrap().is_none());
    assert!(live.secret_text("ORACLE_UNSET").await.unwrap().is_none());
    assert!(live.secret_if_text("ORACLE_UNSET").await.unwrap().is_none());
}

#[rstest]
#[case::true_text("true", Some(true))]
#[case::false_text("False", Some(false))]
#[case::other_text("yes", None)]
#[tokio::test]
async fn live_secret_bool_reads_the_environment(
    #[case] value: &str,
    #[case] expected: Option<bool>,
) {
    let live = environment_only(&[("ORACLE_FLAG", value)]);
    assert_eq!(live.secret_bool("ORACLE_FLAG").await.unwrap(), expected);
}

#[tokio::test]
async fn live_manager_text_true_is_a_text_and_a_flag() {
    let live = live_with_reader(reader(&[("ORACLE_A", "true")]), None, environment(&[]));
    assert_eq!(live.secret_bool("ORACLE_A").await.unwrap(), Some(true));
    assert_eq!(text(&live, "ORACLE_A").await, "true");
    let written = live.secret_if_text("ORACLE_A").await.unwrap();
    assert_eq!(written.as_deref(), Some("true"));
}

#[tokio::test]
async fn live_unhosted_names_still_use_manager_literals() {
    let map = environment(&[("FLAG", "False"), ("WORD", "false")]);
    let manager = reader(&[]);
    let live = live_with_reader(Arc::clone(&manager), Some(Vec::new()), map);
    assert_eq!(live.secret_bool("FLAG").await.unwrap(), Some(false));
    assert!(live.secret_str("FLAG").await.unwrap().is_none());
    assert!(matches!(
        live.secret_text("FLAG").await.unwrap_err(),
        SecretTextError::NotText { name } if name == "FLAG"
    ));
    assert_eq!(live.secret_bool("WORD").await.unwrap(), Some(false));
    assert_eq!(text(&live, "WORD").await, "false");
    let value = live.secret_text("WORD").await.unwrap().unwrap();
    assert_eq!(value.expose_secret(), "false");
    assert!(reads(&manager).is_empty());
}

#[tokio::test]
async fn live_lookup_failure_names_the_secret() {
    let live = environment_only(&[]);
    let failure = live.secret_text(CIRCLE_NAME).await.unwrap_err();
    assert!(matches!(
        failure,
        SecretTextError::Lookup { name, source: SecretLookupError::CircleCiTokenMissing }
            if name == CIRCLE_NAME
    ));
    let passed = live.secret_str(CIRCLE_NAME).await.unwrap_err();
    assert!(matches!(passed, SecretLookupError::CircleCiTokenMissing));
}

#[tokio::test]
async fn live_hosted_keys_send_only_their_names_to_the_reader() {
    let manager = reader(&[("ORACLE_A", "manager-a"), ("ORACLE_B", "manager-b")]);
    let live = live_with_reader(
        Arc::clone(&manager),
        Some(vec!["ORACLE_A".to_owned()]),
        environment(&[("ORACLE_A", "map-a"), ("ORACLE_B", "map-b")]),
    );
    assert_eq!(text(&live, "ORACLE_A").await, "manager-a");
    assert_eq!(text(&live, "ORACLE_B").await, "map-b");
    assert_eq!(reads(&manager), vec!["ORACLE_A".to_owned()]);
}

#[tokio::test]
async fn live_clone_reads_a_value_written_after_it() {
    let live = environment_only(&[]);
    let copy = live.clone();
    live.environment
        .lock()
        .await
        .insert("ORACLE_LATE".to_owned(), "written-later".to_owned());
    assert_eq!(text(&copy, "ORACLE_LATE").await, "written-later");
}

#[tokio::test]
async fn live_swapped_manager_answers_the_next_read() {
    let first = reader(&[("ORACLE_A", "first")]);
    let second = reader(&[("ORACLE_A", "second")]);
    let live = live_with_reader(Arc::clone(&first), None, environment(&[]));
    assert_eq!(text(&live, "ORACLE_A").await, "first");
    let replacement = live_with_reader(Arc::clone(&second), None, environment(&[]));
    let state = replacement.lookup.manager.read().unwrap().clone();
    *live.lookup.manager.write().unwrap() = state;
    assert_eq!(text(&live, "ORACLE_A").await, "second");
    assert_eq!(reads(&first), vec!["ORACLE_A".to_owned()]);
    assert_eq!(reads(&second), vec!["ORACLE_A".to_owned()]);
}

#[tokio::test]
async fn live_reader_answers_change_between_reads() {
    let manager = reader(&[("ORACLE_A", "before")]);
    let live = live_with_reader(Arc::clone(&manager), None, environment(&[]));
    assert_eq!(text(&live, "ORACLE_A").await, "before");
    manager
        .answers
        .lock()
        .unwrap()
        .insert("ORACLE_A".to_owned(), "after".to_owned());
    assert_eq!(text(&live, "ORACLE_A").await, "after");
}

#[tokio::test]
async fn live_first_str_answers_the_first_set_name() {
    let manager = reader(&[("ORACLE_B", "manager-b")]);
    let live = live_with_reader(Arc::clone(&manager), None, environment(&[]));
    let names = ["ORACLE_A", "ORACLE_B", "ORACLE_C"];
    let first = live.first_str(&names).await.unwrap().unwrap();
    assert_eq!(first.expose_secret(), "manager-b");
    let asked = vec!["ORACLE_A".to_owned(), "ORACLE_B".to_owned()];
    assert_eq!(reads(&manager), asked);
}

#[tokio::test]
async fn live_first_str_without_a_set_name_is_none() {
    let live = environment_only(&[("ORACLE_A", ""), ("ORACLE_B", "true")]);
    let names = ["ORACLE_A", "ORACLE_B", "ORACLE_C"];
    assert!(live.first_str(&names).await.unwrap().is_none());
}

struct NestedRead {
    inner: LiveSecrets,
}

impl CustomSecretManager for NestedRead {
    fn secret_manager_name(&self) -> &'static str {
        "nested"
    }

    fn async_read_secret<'borrowed>(
        &'borrowed self,
        _name: &'borrowed str,
        _params: Option<&'borrowed CustomParams>,
    ) -> CustomSecretFuture<'borrowed, Option<SecretString>> {
        Box::pin(async move { Ok(self.inner.secret_str("inner").await.unwrap()) })
    }

    fn sync_read_secret(
        &self,
        secret_name: &str,
        _params: Option<&CustomParams>,
    ) -> Result<Option<SecretString>, CustomSecretError> {
        Ok(Some(SecretString::from(secret_name)))
    }
}

fn nested_reader(inner: LiveSecrets) -> LiveSecrets {
    let live = environment_only(&[]);
    *live.lookup.manager.write().unwrap() = Some(Arc::new(ManagerState {
        client: SecretManagerClient::Custom(Arc::new(NestedRead { inner })),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::Custom),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    }));
    live
}

#[tokio::test]
async fn bounded_read_keeps_nested_plain_reads_synchronous() {
    let live = nested_reader(nested_reader(environment_only(&[])));
    let deadline = Instant::now().checked_add(Duration::from_secs(30)).unwrap();
    let result = live
        .secret_str_until("outer", deadline)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.unwrap().expose_secret(), "inner");
    assert_eq!(text(&live, "outer").await, "outer");
}
