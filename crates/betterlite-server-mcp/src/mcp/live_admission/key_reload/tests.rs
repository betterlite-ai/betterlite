#![cfg(test)]
use super::super::{
    AdmissionRejection, INVALID_CREDENTIAL_DETAIL, LiveAdmissionSettings, testing::key, tests::live,
};
use betterlite_auth::admitted_key::key_identity;
use betterlite_models::key_digest::hashing::hash_token;
use rstest::rstest;
use secrecy::SecretString;

#[tokio::test]
async fn reload_master_without_database() {
    let mut admission = live();
    admission.settings.master_key = Some(SecretString::from("master"));
    admission.settings.admin_name = "chosen-admin".to_owned();
    admission.store.database = false;
    admission.store.key = key(r#"{"blocked":true}"#).unwrap();
    let result = admission
        .reload_admitted_key(&hash_token("master"), true)
        .await
        .unwrap();
    assert_eq!(key_identity(&result).user_id, Some("chosen-admin"));
    assert!(admission.store.calls.lock().unwrap().is_empty());
}
#[rstest]
#[case::absent_db(false, None, 500, "Server misconfigured: no database connection")]
#[case::refused(true, Some(401), 401, INVALID_CREDENTIAL_DETAIL)]
#[case::outage(true, Some(503), 503, "outage")]
#[tokio::test]
async fn reload_http(
    #[case] database: bool,
    #[case] failure: Option<u16>,
    #[case] status: u16,
    #[case] detail: &str,
) {
    let mut admission = live();
    admission.store.database = database;
    admission.store.failure = failure;
    let error = admission
        .reload_admitted_key("hash", false)
        .await
        .unwrap_err();
    assert!(
        matches!(error, AdmissionRejection::Http { status: actual, detail: text } if actual == status && text == detail)
    );
    assert_eq!(
        admission.store.calls.lock().unwrap().len(),
        usize::from(database)
    );
}
#[tokio::test]
async fn reload_other_keeps_cause() {
    let mut admission = live();
    admission.store.failure = Some(500);
    assert!(
        matches!(admission.reload_admitted_key("hash", false).await, Err(AdmissionRejection::KeyRead(error)) if error.to_string() == "original")
    );
}
#[rstest]
#[case::blocked(r#"{"blocked":true,"user_id":"owner"}"#)]
#[case::expired(r#"{"expires":"2020-01-01","user_id":"owner"}"#)]
#[tokio::test]
async fn reload_inactive_skips_owner(#[case] fields: &str) {
    let mut admission = live();
    admission.store.key = key(fields).unwrap();
    assert!(
        matches!(admission.reload_admitted_key("hash", true).await, Err(AdmissionRejection::Http { status: 401, detail }) if detail == INVALID_CREDENTIAL_DETAIL)
    );
    assert_eq!(*admission.store.calls.lock().unwrap(), ["key:hash:true"]);
}
#[rstest]
#[case::cached(false)]
#[case::fresh(true)]
#[tokio::test]
async fn reload_reads_owner_last(#[case] fresh: bool) {
    let admission = live();
    let result = admission.reload_admitted_key("hash", fresh).await.unwrap();
    assert_eq!(key_identity(&result).user_id, Some("owner"));
    assert_eq!(
        *admission.store.calls.lock().unwrap(),
        [format!("key:hash:{fresh}"), "user:owner".to_owned()]
    );
}

#[test]
fn reload_default_settings() {
    let settings = LiveAdmissionSettings::default();
    assert!(settings.master_key.is_none());
    assert_eq!(settings.admin_name, "default_user_id");
}
