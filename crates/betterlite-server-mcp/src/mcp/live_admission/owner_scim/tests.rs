#![cfg(test)]
use super::super::{AdmissionRejection, INVALID_CREDENTIAL_DETAIL, testing::key, tests::live};
use rstest::rstest;

#[rstest]
#[case::missing(None, true)]
#[case::no_metadata(Some(r#"{"user_id":"owner"}"#), true)]
#[case::null_metadata(Some(r#"{"user_id":"owner","metadata":null}"#), true)]
#[case::null(Some(r#"{"user_id":"owner","metadata":{"scim_active":null}}"#), true)]
#[case::zero(Some(r#"{"user_id":"owner","metadata":{"scim_active":0}}"#), true)]
#[case::text(
    Some(r#"{"user_id":"owner","metadata":{"scim_active":"false"}}"#),
    true
)]
#[case::active(Some(r#"{"user_id":"owner","metadata":{"scim_active":true}}"#), true)]
#[case::inactive(Some(r#"{"user_id":"owner","metadata":{"scim_active":false}}"#), false)]
#[tokio::test]
async fn owner_scim(#[case] row: Option<&str>, #[case] allowed: bool) {
    let mut admission = live();
    admission.store.owner = Ok(row.map(|text| serde_json::from_str(text).unwrap()));
    let result = admission
        .reject_if_owner_scim_deactivated(&admission.store.key)
        .await;
    if allowed {
        result.unwrap();
    } else {
        assert!(
            matches!(result, Err(AdmissionRejection::Http { status: 401, detail }) if detail == INVALID_CREDENTIAL_DETAIL)
        );
    }
    assert_eq!(*admission.store.calls.lock().unwrap(), ["user:owner"]);
}
#[tokio::test]
async fn owner_fail_open_and_absent() {
    let mut admission = live();
    admission.store.owner = Err(());
    admission
        .reject_if_owner_scim_deactivated(&admission.store.key)
        .await
        .unwrap();
    admission
        .reject_if_owner_scim_deactivated(&key("{}").unwrap())
        .await
        .unwrap();
    assert_eq!(*admission.store.calls.lock().unwrap(), ["user:owner"]);
}

use std::io::{self, Write};
use std::sync::{Arc, Mutex};
use tracing::subscriber::set_default;

struct LogWriter(Arc<Mutex<Vec<u8>>>);
impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0
            .lock()
            .map_err(|error| io::Error::other(error.to_string()))?
            .extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
#[tokio::test]
async fn owner_lookup_failure_is_logged_at_debug() {
    let buffer = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&buffer);
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(move || LogWriter(Arc::clone(&sink)))
        .finish();
    let _guard = set_default(subscriber);
    let mut admission = live();
    admission.store.owner = Err(());
    admission
        .reject_if_owner_scim_deactivated(&admission.store.key)
        .await
        .unwrap();
    let log = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
    assert!(log.contains("DEBUG"));
    assert!(log.contains("bridge admission: user lookup failed, skipping SCIM gate"));
    assert!(log.contains("owner read"));
}
