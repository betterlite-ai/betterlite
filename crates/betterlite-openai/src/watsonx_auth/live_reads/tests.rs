#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;

use super::{AuthNames, CredentialReads, api_param_names, auth_names, credential_names};
use crate::watsonx_auth::environment::WatsonxEnvironment;
use crate::watsonx_auth::types::WatsonxParams;

const KEY_CHAIN: [&str; 4] = [
    "WATSONX_APIKEY",
    "WATSONX_API_KEY",
    "WX_API_KEY",
    "WATSONX_ZENAPIKEY",
];
const BASE_CHAIN: [&str; 4] = ["WATSONX_API_BASE", "WATSONX_URL", "WX_URL", "WML_URL"];

fn reader(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = RecordingReader::default();
    recording.answers.lock().unwrap().extend(
        answers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    Arc::new(recording)
}

// hosted_keys unset, so the reader is asked for every name
fn every_name(recording: &Arc<RecordingReader>) -> LiveSecrets {
    live_with_reader(
        Arc::clone(recording),
        None,
        Arc::new(AsyncMutex::new(BTreeMap::new())),
    )
}

fn reads(recording: &RecordingReader) -> Vec<String> {
    recording.reads.lock().unwrap().clone()
}

fn params(text: &str) -> WatsonxParams {
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn watsonx_live_credential_names_read_the_key_then_the_base_chain() {
    let recording = reader(&[]);
    let mut answers = BTreeMap::new();
    let wanted = CredentialReads::from_call(&WatsonxParams::new(), None, None);
    credential_names(wanted, &every_name(&recording), &mut answers)
        .await
        .unwrap();
    assert_eq!(reads(&recording), [KEY_CHAIN, BASE_CHAIN].concat());
    assert!(answers.is_empty());
}

#[tokio::test]
async fn watsonx_live_a_set_key_reads_no_key_name() {
    let recording = reader(&[]);
    let key = SecretString::from("call-key");
    let mut answers = BTreeMap::new();
    let wanted = CredentialReads::from_call(&WatsonxParams::new(), Some(&key), None);
    credential_names(wanted, &every_name(&recording), &mut answers)
        .await
        .unwrap();
    assert_eq!(reads(&recording), BASE_CHAIN);
}

#[tokio::test]
async fn watsonx_live_an_apikey_and_url_param_read_nothing() {
    let recording = reader(&[]);
    let mut answers = BTreeMap::new();
    let given = params(r#"{"apikey": "param-key", "url": "https://param.test"}"#);
    let wanted = CredentialReads::from_call(&given, None, None);
    credential_names(wanted, &every_name(&recording), &mut answers)
        .await
        .unwrap();
    assert!(reads(&recording).is_empty());
}

#[tokio::test]
async fn watsonx_live_auth_names_with_nothing_set_reach_the_iam_names() {
    let recording = reader(&[]);
    let mut answers = BTreeMap::new();
    let empty = WatsonxParams::new();
    let call = AuthNames {
        authorized: false,
        params: &empty,
        api_key: None,
    };
    auth_names(call, &every_name(&recording), &mut answers)
        .await
        .unwrap();
    assert!(answers.is_empty());
    assert_eq!(
        reads(&recording),
        [
            "WATSONX_TOKEN",
            "WATSONX_ZENAPIKEY",
            "WX_API_KEY",
            "WATSONX_API_KEY",
            "WATSONX_APIKEY",
            "WATSONX_ZENAPIKEY",
        ]
    );
}

#[tokio::test]
async fn watsonx_live_a_managed_key_reaches_the_iam_url() {
    let recording = reader(&[("WATSONX_APIKEY", "vault-key")]);
    let mut answers = BTreeMap::new();
    let call = AuthNames {
        authorized: false,
        params: &WatsonxParams::new(),
        api_key: None,
    };
    auth_names(call, &every_name(&recording), &mut answers)
        .await
        .unwrap();
    assert_eq!(
        reads(&recording),
        [
            "WATSONX_TOKEN",
            "WATSONX_ZENAPIKEY",
            "WX_API_KEY",
            "WATSONX_API_KEY",
            "WATSONX_APIKEY",
            "WATSONX_IAM_URL",
        ]
    );
    assert_eq!(answers["WX_API_KEY"], "vault-key");
}

#[tokio::test]
async fn watsonx_live_an_answered_token_still_reads_the_zen_key_and_no_iam_name() {
    let recording = reader(&[("WATSONX_TOKEN", "vault-token")]);
    let mut answers = BTreeMap::new();
    let empty = WatsonxParams::new();
    let call = AuthNames {
        authorized: false,
        params: &empty,
        api_key: None,
    };
    auth_names(call, &every_name(&recording), &mut answers)
        .await
        .unwrap();
    assert_eq!(reads(&recording), ["WATSONX_TOKEN", "WATSONX_ZENAPIKEY"]);
    assert_eq!(
        answers,
        BTreeMap::from([(String::from("WATSONX_TOKEN"), String::from("vault-token"))])
    );
}

#[tokio::test]
async fn watsonx_live_a_passed_key_reads_only_the_iam_url_on_the_iam_path() {
    let recording = reader(&[]);
    let mut answers = BTreeMap::new();
    let key = SecretString::from("call-key");
    let empty = WatsonxParams::new();
    let call = AuthNames {
        authorized: false,
        params: &empty,
        api_key: Some(&key),
    };
    auth_names(call, &every_name(&recording), &mut answers)
        .await
        .unwrap();
    assert_eq!(
        reads(&recording),
        ["WATSONX_TOKEN", "WATSONX_ZENAPIKEY", "WATSONX_IAM_URL"]
    );
}

#[tokio::test]
async fn watsonx_live_an_authorization_header_reads_nothing() {
    let recording = reader(&[]);
    let mut answers = BTreeMap::new();
    let empty = WatsonxParams::new();
    let call = AuthNames {
        authorized: true,
        params: &empty,
        api_key: None,
    };
    auth_names(call, &every_name(&recording), &mut answers)
        .await
        .unwrap();
    assert!(reads(&recording).is_empty());
}

#[tokio::test]
async fn watsonx_live_token_and_zen_params_skip_their_names() {
    let recording = reader(&[]);
    let mut answers = BTreeMap::new();
    let given = params(r#"{"token": "param-token", "zen_api_key": "param-zen"}"#);
    let call = AuthNames {
        authorized: false,
        params: &given,
        api_key: None,
    };
    auth_names(call, &every_name(&recording), &mut answers)
        .await
        .unwrap();
    assert!(reads(&recording).is_empty());
}

#[tokio::test]
async fn watsonx_live_a_project_param_reads_the_region_then_the_space_chain() {
    let recording = reader(&[]);
    let mut answers = BTreeMap::new();
    let given = params(r#"{"project_id": "param-project"}"#);
    api_param_names(&given, &every_name(&recording), &mut answers)
        .await
        .unwrap();
    assert_eq!(
        reads(&recording),
        [
            "WATSONX_REGION",
            "WX_REGION",
            "REGION",
            "WATSONX_DEPLOYMENT_SPACE_ID",
            "WATSONX_SPACE_ID",
            "WX_SPACE_ID",
            "SPACE_ID",
        ]
    );
}

#[tokio::test]
async fn watsonx_live_an_answer_lands_under_the_first_name_from_lookup_reads() {
    let recording = reader(&[("WML_URL", "https://wml.test"), ("WX_API_KEY", "wx-key")]);
    let mut answers = BTreeMap::new();
    let wanted = CredentialReads::from_call(&WatsonxParams::new(), None, None);
    credential_names(wanted, &every_name(&recording), &mut answers)
        .await
        .unwrap();
    let environment = WatsonxEnvironment::from_lookup(&answers);
    assert_eq!(environment.api_base(), Some("https://wml.test"));
    let key = environment
        .watsonx_apikey
        .map(|secret| secret.expose_secret().to_owned());
    assert_eq!(key.as_deref(), Some("wx-key"));
}

#[tokio::test]
async fn watsonx_live_base_only_reads_the_base_chain_and_no_key_name() {
    let recording = reader(&[]);
    let mut answers = BTreeMap::new();
    let wanted = CredentialReads::base_only(None);
    credential_names(wanted, &every_name(&recording), &mut answers)
        .await
        .unwrap();
    assert_eq!(reads(&recording), BASE_CHAIN);
}
