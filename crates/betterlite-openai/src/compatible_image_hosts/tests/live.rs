use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::SecretString;

use super::super::Host;
use super::super::credentials::{complete_url, validate_environment};
use super::super::error::ImageCredentialError;
use crate::api::image_contracts::records::ImageHeaders;

const AIML: &str = "AIML_API_KEY";
const COMET: &str = "COMETAPI_KEY";
const BASE: &str = "COMETAPI_BASE_URL";

#[tokio::test]
async fn live_hosted_aiml_key() {
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap()
        .insert(AIML.to_owned(), "vault".to_owned());
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![AIML.to_owned()]),
        Arc::default(),
    );
    *secrets.environment.lock().await = BTreeMap::from([
        (AIML.to_owned(), "local".to_owned()),
        ("AIML_API_BASE".to_owned(), "https://local/v1/".to_owned()),
        (COMET.to_owned(), "map".to_owned()),
    ]);
    let headers = validate_environment(Host::Aiml, &secrets, None, &ImageHeaders::new())
        .await
        .unwrap();
    assert_eq!(headers["Authorization"], "Bearer vault");
    let url = complete_url(Host::Aiml, &secrets, None).await.unwrap();
    assert_eq!(url, "https://local/v1/images/generations");
    let other = validate_environment(Host::CometApi, &secrets, None, &ImageHeaders::new())
        .await
        .unwrap();
    assert_eq!(other["Authorization"], "Bearer map");
    assert_eq!(*reader.reads.lock().unwrap(), [AIML]);
}

#[tokio::test]
async fn live_comet_rotation() {
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    reader
        .answers
        .lock()
        .unwrap()
        .insert(COMET.to_owned(), "old".to_owned());
    let first = validate_environment(Host::CometApi, &secrets, None, &ImageHeaders::new())
        .await
        .unwrap();
    reader
        .answers
        .lock()
        .unwrap()
        .insert(COMET.to_owned(), "new".to_owned());
    let second = validate_environment(Host::CometApi, &secrets, None, &ImageHeaders::new())
        .await
        .unwrap();
    assert_eq!(first["Authorization"], "Bearer old");
    assert_eq!(second["Authorization"], "Bearer new");
    assert_eq!(*reader.reads.lock().unwrap(), [COMET, COMET]);
}

#[rstest]
#[case::aiml(Host::Aiml, None, "Bearer first", &[AIML])]
#[case::comet(Host::CometApi, None, "Bearer first", &[COMET])]
#[case::aiml_explicit(Host::Aiml, Some("own"), "Bearer own", &[])]
#[case::comet_explicit(Host::CometApi, Some("own"), "Bearer own", &[])]
#[case::aiml_empty(Host::Aiml, Some(""), "Bearer first", &[AIML])]
#[case::comet_empty(Host::CometApi, Some(""), "Bearer first", &[COMET])]
#[tokio::test]
async fn live_key_order(
    #[case] host: Host,
    #[case] passed: Option<&str>,
    #[case] expected: &str,
    #[case] reads: &[&str],
) {
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    *reader.answers.lock().unwrap() = BTreeMap::from([
        (AIML.to_owned(), "first".to_owned()),
        ("AIMLAPI_KEY".to_owned(), "second".to_owned()),
        (COMET.to_owned(), "first".to_owned()),
        ("COMETAPI_API_KEY".to_owned(), "second".to_owned()),
    ]);
    let key = passed.map(SecretString::from);
    let headers = validate_environment(host, &secrets, key.as_ref(), &ImageHeaders::new())
        .await
        .unwrap();
    assert_eq!(headers["Authorization"], expected);
    assert_eq!(*reader.reads.lock().unwrap(), reads);
}

#[rstest]
#[case::aiml(Host::Aiml, None, "https://aiml", &["AIML_API_BASE"])]
#[case::comet(Host::CometApi, None, "https://comet/v1", &[BASE])]
#[case::aiml_explicit(Host::Aiml, Some("https://own"), "https://own", &[])]
#[case::comet_explicit(Host::CometApi, Some("https://own"), "https://own", &[])]
#[case::aiml_empty(Host::Aiml, Some(""), "https://aiml", &["AIML_API_BASE"])]
#[case::comet_empty(Host::CometApi, Some(""), "https://comet/v1", &[BASE])]
#[tokio::test]
async fn live_base_order(
    #[case] host: Host,
    #[case] passed: Option<&str>,
    #[case] expected: &str,
    #[case] reads: &[&str],
) {
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    *reader.answers.lock().unwrap() = BTreeMap::from([
        ("AIML_API_BASE".to_owned(), "https://aiml/v1//".to_owned()),
        (BASE.to_owned(), "https://comet/v1//".to_owned()),
        ("COMETAPI_API_BASE".to_owned(), "https://second".to_owned()),
    ]);
    let url = complete_url(host, &secrets, passed).await.unwrap();
    assert_eq!(url, format!("{expected}/v1/images/generations"));
    assert_eq!(*reader.reads.lock().unwrap(), reads);
}

#[rstest]
#[case::aiml(Host::Aiml, "https://api.aimlapi.com", &["AIML_API_BASE", AIML, "AIMLAPI_KEY"])]
#[case::comet(Host::CometApi, "https://api.cometapi.com", &[BASE, "COMETAPI_API_BASE", COMET, "COMETAPI_API_KEY"])]
#[tokio::test]
async fn live_defaults_and_missing_keys(
    #[case] host: Host,
    #[case] expected: &str,
    #[case] reads: &[&str],
) {
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let url = complete_url(host, &secrets, None).await.unwrap();
    assert_eq!(url, format!("{expected}/v1/images/generations"));
    let error = validate_environment(host, &secrets, None, &ImageHeaders::new())
        .await
        .unwrap_err();
    assert!(matches!(
        (host, error),
        (Host::Aiml, ImageCredentialError::MissingAimlKey)
            | (Host::CometApi, ImageCredentialError::MissingCometApiKey)
    ));
    assert_eq!(*reader.reads.lock().unwrap(), reads);
}

#[tokio::test]
async fn live_boolean_falls_through() {
    let secrets = super::secrets(&[
        (COMET, "true"),
        ("COMETAPI_API_KEY", "fallback"),
        (BASE, "false"),
        ("COMETAPI_API_BASE", "https://second"),
    ]);
    let headers = validate_environment(Host::CometApi, &secrets, None, &ImageHeaders::new())
        .await
        .unwrap();
    let url = complete_url(Host::CometApi, &secrets, None).await.unwrap();
    assert_eq!(headers["Authorization"], "Bearer fallback");
    assert_eq!(url, "https://second/v1/images/generations");
}
