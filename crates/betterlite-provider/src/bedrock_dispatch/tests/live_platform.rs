#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;

use super::super::BedrockChatPrepared;
use super::super::platform::live_platform_environment;
use super::execution::{configured_with, prepare, signed_call};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;

const MODEL: &str = "claude_platform/claude-sonnet-4-5";
const AWS_WORKSPACE_ID: &str = "ANTHROPIC_AWS_WORKSPACE_ID";
const WORKSPACE_ID: &str = "ANTHROPIC_WORKSPACE_ID";
const AWS_API_KEY: &str = "ANTHROPIC_AWS_API_KEY";
const AWS_BASE_URL: &str = "ANTHROPIC_AWS_BASE_URL";
const AWS_API_BASE: &str = "ANTHROPIC_AWS_API_BASE";

// One Claude platform deployment whose hosted names the reader answers; every other name reads the map.
fn platform(
    extra: &str,
    hosted: &[&str],
    map: &[(&str, &str)],
) -> (Deployment, Arc<RecordingReader>) {
    let source = format!(
        "model_list:\n  - model_name: first\n    litellm_params:\n      model: bedrock/{MODEL}\n      api_base: https://upstream.example\n      aws_access_key_id: first-access\n      aws_secret_access_key: secret-one\n      aws_region_name: us-east-1\n{extra}"
    );
    let mut environment =
        BTreeMap::from([("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned())]);
    for (name, value) in map {
        environment.insert((*name).to_owned(), (*value).to_owned());
    }
    let reader = Arc::new(RecordingReader::default());
    let hosted_keys = hosted.iter().map(|name| (*name).to_owned()).collect();
    let live = Arc::new(AsyncMutex::new(environment.clone()));
    let secrets = live_with_reader(Arc::clone(&reader), Some(hosted_keys), live);
    let mut inputs = configured_with(&source, environment, secrets);
    MODEL.clone_into(&mut inputs.model);
    (inputs, reader)
}

#[tokio::test]
async fn live_platform_aws_workspace_from_the_reader_reaches_the_request() {
    let (mut inputs, reader) = platform("", &[AWS_WORKSPACE_ID, WORKSPACE_ID], &[]);
    reader
        .answers
        .lock()
        .unwrap()
        .insert(AWS_WORKSPACE_ID.to_owned(), "vault-workspace".to_owned());
    inputs.api_key = Some(SecretString::from("trusted"));
    let (_, headers, _) = signed_call(&inputs, prepare(&inputs, false)).await;
    assert_eq!(
        headers.get("anthropic-workspace-id").unwrap(),
        "vault-workspace"
    );
    assert_eq!(*reader.reads.lock().unwrap(), [AWS_WORKSPACE_ID]);
}

#[tokio::test]
async fn live_platform_deployment_workspace_alias_asks_neither_name() {
    let alias = "      workspace_id: deployment-workspace\n";
    let (mut inputs, reader) = platform(alias, &[AWS_WORKSPACE_ID, WORKSPACE_ID], &[]);
    reader
        .answers
        .lock()
        .unwrap()
        .insert(AWS_WORKSPACE_ID.to_owned(), "vault-workspace".to_owned());
    inputs.api_key = Some(SecretString::from("trusted"));
    let (_, headers, _) = signed_call(&inputs, prepare(&inputs, false)).await;
    assert_eq!(
        headers.get("anthropic-workspace-id").unwrap(),
        "deployment-workspace"
    );
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_platform_aws_api_key_from_the_reader_skips_sigv4() {
    let (inputs, reader) = platform("", &[AWS_API_KEY], &[(AWS_WORKSPACE_ID, "workspace")]);
    reader
        .answers
        .lock()
        .unwrap()
        .insert(AWS_API_KEY.to_owned(), "vault-key".to_owned());
    let (_, first, _) = signed_call(&inputs, prepare(&inputs, false)).await;
    reader
        .answers
        .lock()
        .unwrap()
        .insert(AWS_API_KEY.to_owned(), "vault-rotated".to_owned());
    let (_, second, _) = signed_call(&inputs, prepare(&inputs, false)).await;
    assert!(!first.contains_key("authorization"));
    assert_eq!(first.get("x-api-key").unwrap(), "vault-key");
    assert!(!second.contains_key("authorization"));
    assert_eq!(second.get("x-api-key").unwrap(), "vault-rotated");
    assert_eq!(*reader.reads.lock().unwrap(), [AWS_API_KEY, AWS_API_KEY]);
}

#[tokio::test]
async fn live_platform_call_api_base_asks_no_base_name() {
    let hosted = [AWS_BASE_URL, AWS_API_BASE];
    let (mut inputs, reader) = platform("", &hosted, &[(AWS_WORKSPACE_ID, "workspace")]);
    reader
        .answers
        .lock()
        .unwrap()
        .insert(AWS_BASE_URL.to_owned(), "https://vault.example".to_owned());
    inputs.api_key = Some(SecretString::from("trusted"));
    let (configured, _, _) = signed_call(&inputs, prepare(&inputs, false)).await;
    assert_eq!(configured, "https://upstream.example/v1/messages");
    assert!(reader.reads.lock().unwrap().is_empty());
    inputs.api_base = String::new();
    let (unset, _, _) = signed_call(&inputs, prepare(&inputs, false)).await;
    assert_eq!(unset, "https://vault.example/v1/messages");
    assert_eq!(*reader.reads.lock().unwrap(), [AWS_BASE_URL]);
}

// validate_environment refuses a call with no workspace before it reads the key, and get_complete_url never runs
#[tokio::test]
async fn live_platform_missing_workspace_asks_no_key_or_base() {
    let hosted = [
        AWS_WORKSPACE_ID,
        WORKSPACE_ID,
        AWS_API_KEY,
        AWS_BASE_URL,
        AWS_API_BASE,
    ];
    let (mut inputs, reader) = platform("", &hosted, &[]);
    inputs.api_base = String::new();
    let PreparedRequest::BedrockChat(BedrockChatPrepared(inner)) = prepare(&inputs, false) else {
        panic!("expected a Bedrock chat call")
    };
    let (shared, runtime, index) = inputs.bedrock().unwrap();
    let environment = live_platform_environment(&shared.secrets, &inner.completion, runtime, index)
        .await
        .unwrap();
    assert!(environment.anthropic_aws_api_key.is_none());
    assert!(environment.anthropic_aws_base_url.is_none());
    assert_eq!(
        *reader.reads.lock().unwrap(),
        [AWS_WORKSPACE_ID, WORKSPACE_ID]
    );
}
