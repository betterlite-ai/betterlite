#![cfg(test)]

use std::collections::BTreeMap;
use std::iter::repeat_with;
use std::sync::Arc;

use betterlite_models::params::ParameterError;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;

use crate::anthropic_dispatch::native::tests::support::wire;
use crate::anthropic_dispatch::tests::gateway::support::{self, Harness};
use crate::operation::OperationError;

const REPLY: &str = r#"{"id":"msg_live","type":"message","role":"assistant","model":"claude-3-haiku-20240307","content":[{"type":"text","text":"live answer"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":2}}"#;
const BODY: &str =
    r#"{"model":"claude-3-haiku-20240307","messages":[{"role":"user","content":"hi"}]}"#;
const API_KEY: &str = "ANTHROPIC_API_KEY";
const API_BASE: &str = "ANTHROPIC_API_BASE";
const BASE_URL: &str = "ANTHROPIC_BASE_URL";
const DISABLE_SUFFIX: &str = "LITELLM_ANTHROPIC_DISABLE_URL_SUFFIX";
const AUTH_TOKEN: &str = "ANTHROPIC_AUTH_TOKEN";
const OAUTH: &str = "Bearer sk-ant-oat01-live";
const PLAIN: &str = "Bearer plain-token";

type Map = Arc<AsyncMutex<BTreeMap<String, String>>>;

struct Live {
    harness: Harness,
    reader: Arc<RecordingReader>,
    environment: Map,
}

// The runtime is built over an empty live map, so every name a test writes lands after it exists.
async fn live_harness(hosted: &[&str], calls: usize) -> Live {
    let reader = Arc::new(RecordingReader::default());
    let environment = Map::default();
    let hosted_keys = hosted.iter().map(|name| (*name).to_owned()).collect();
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(hosted_keys),
        Arc::clone(&environment),
    );
    let answers = repeat_with(|| wire::Answer {
        status: 200,
        content_type: "application/json",
        body: String::from(REPLY),
    })
    .take(calls)
    .collect();
    Live {
        harness: Harness::live(answers, secrets).await,
        reader,
        environment,
    }
}

#[tokio::test]
async fn live_map_key_beats_the_manager_in_stage_one() {
    let mut live = live_harness(&[API_KEY], 1).await;
    live.reader
        .answers
        .lock()
        .unwrap()
        .insert(API_KEY.to_owned(), "sk-vault".to_owned());
    let base = live.harness.base.clone();
    let mut map = live.environment.lock().await;
    map.insert(API_KEY.to_owned(), "sk-map".to_owned());
    map.insert(API_BASE.to_owned(), base);
    drop(map);
    support::complete(&live.harness, support::chat(BODY))
        .await
        .unwrap();
    let requests = live.harness.requests().await;
    assert_eq!(requests[0].header("x-api-key"), Some("sk-map"));
    assert!(live.reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_map_api_base_is_the_upstream_and_base_url_stays_unasked() {
    let mut live = live_harness(&[BASE_URL], 1).await;
    let base = live.harness.base.clone();
    let mut map = live.environment.lock().await;
    map.insert(API_KEY.to_owned(), "sk-map".to_owned());
    map.insert(API_BASE.to_owned(), format!("{base}/mapped"));
    drop(map);
    support::complete(&live.harness, support::chat(BODY))
        .await
        .unwrap();
    let requests = live.harness.requests().await;
    assert_eq!(requests[0].path, "/mapped/v1/messages");
    assert!(live.reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_map_writes_reach_the_next_call() {
    let mut live = live_harness(&[], 2).await;
    let base = live.harness.base.clone();
    let mut map = live.environment.lock().await;
    map.insert(API_KEY.to_owned(), "sk-first".to_owned());
    map.insert(API_BASE.to_owned(), base);
    drop(map);
    support::complete(&live.harness, support::chat(BODY))
        .await
        .unwrap();
    live.environment
        .lock()
        .await
        .insert(API_KEY.to_owned(), "sk-second".to_owned());
    support::complete(&live.harness, support::chat(BODY))
        .await
        .unwrap();
    let requests = live.harness.requests().await;
    assert_eq!(requests[0].header("x-api-key"), Some("sk-first"));
    assert_eq!(requests[1].header("x-api-key"), Some("sk-second"));
}

#[tokio::test]
async fn live_disable_suffix_flip_changes_the_next_url() {
    let mut live = live_harness(&[], 2).await;
    let base = live.harness.base.clone();
    let mut map = live.environment.lock().await;
    map.insert(API_KEY.to_owned(), "sk-map".to_owned());
    map.insert(API_BASE.to_owned(), format!("{base}/custom"));
    drop(map);
    support::complete(&live.harness, support::chat(BODY))
        .await
        .unwrap();
    live.environment
        .lock()
        .await
        .insert(DISABLE_SUFFIX.to_owned(), "true".to_owned());
    support::complete(&live.harness, support::chat(BODY))
        .await
        .unwrap();
    let requests = live.harness.requests().await;
    assert_eq!(requests[0].path, "/custom/v1/messages");
    assert_eq!(requests[1].path, "/custom");
}

#[tokio::test]
async fn live_boolean_api_base_answers_an_error_naming_it() {
    let live = live_harness(&[], 0).await;
    let mut map = live.environment.lock().await;
    map.insert(API_KEY.to_owned(), "sk-map".to_owned());
    map.insert(API_BASE.to_owned(), "True".to_owned());
    drop(map);
    let Err(OperationError::Provider { response }) =
        support::complete(&live.harness, support::chat(BODY)).await
    else {
        panic!("a boolean base is a read failure");
    };
    assert_eq!(response.status, 500);
    let message = String::from_utf8(response.body).unwrap();
    assert!(message.contains(API_BASE), "{message}");
    assert!(!message.contains("sk-map"), "{message}");
}

#[tokio::test]
async fn live_manager_key_fills_an_unset_stage_one_key() {
    let mut live = live_harness(&[API_KEY, AUTH_TOKEN], 2).await;
    live.reader.answers.lock().unwrap().extend([
        (API_KEY.to_owned(), "vault-first".to_owned()),
        (AUTH_TOKEN.to_owned(), "vault-token".to_owned()),
    ]);
    let base = live.harness.base.clone();
    live.environment
        .lock()
        .await
        .insert(API_BASE.to_owned(), base);
    support::complete(&live.harness, support::chat(BODY))
        .await
        .unwrap();
    live.reader
        .answers
        .lock()
        .unwrap()
        .insert(API_KEY.to_owned(), "vault-second".to_owned());
    support::complete(&live.harness, support::chat(BODY))
        .await
        .unwrap();
    let requests = live.harness.requests().await;
    assert_eq!(requests[0].header("x-api-key"), Some("vault-first"));
    assert_eq!(requests[1].header("x-api-key"), Some("vault-second"));
    assert_eq!(requests[1].header("authorization"), None);
    assert_eq!(*live.reader.reads.lock().unwrap(), [API_KEY, API_KEY]);
}

#[tokio::test]
async fn live_empty_map_key_still_asks_the_manager() {
    let mut live = live_harness(&[API_KEY], 1).await;
    live.reader
        .answers
        .lock()
        .unwrap()
        .insert(API_KEY.to_owned(), "vault-key".to_owned());
    let base = live.harness.base.clone();
    let mut map = live.environment.lock().await;
    map.insert(API_KEY.to_owned(), String::new());
    map.insert(API_BASE.to_owned(), base);
    drop(map);
    support::complete(&live.harness, support::chat(BODY))
        .await
        .unwrap();
    let requests = live.harness.requests().await;
    assert_eq!(requests[0].header("x-api-key"), Some("vault-key"));
    assert_eq!(*live.reader.reads.lock().unwrap(), [API_KEY]);
}

#[tokio::test]
async fn live_auth_token_is_asked_only_past_an_unset_key() {
    let mut live = live_harness(&[API_KEY, AUTH_TOKEN], 1).await;
    live.reader
        .answers
        .lock()
        .unwrap()
        .insert(AUTH_TOKEN.to_owned(), "vault-token".to_owned());
    let base = live.harness.base.clone();
    live.environment
        .lock()
        .await
        .insert(API_BASE.to_owned(), base);
    support::complete(&live.harness, support::chat(BODY))
        .await
        .unwrap();
    let requests = live.harness.requests().await;
    assert_eq!(
        requests[0].header("authorization"),
        Some("Bearer vault-token")
    );
    assert_eq!(requests[0].header("x-api-key"), None);
    assert_eq!(*live.reader.reads.lock().unwrap(), [API_KEY, AUTH_TOKEN]);
}

// get_secret_str keeps an empty answer, and validate_environment only asks for the token past None
#[tokio::test]
async fn live_empty_manager_key_is_sent_and_the_token_stays_unasked() {
    let mut live = live_harness(&[API_KEY, AUTH_TOKEN], 1).await;
    live.reader.answers.lock().unwrap().extend([
        (API_KEY.to_owned(), String::new()),
        (AUTH_TOKEN.to_owned(), "vault-token".to_owned()),
    ]);
    let base = live.harness.base.clone();
    live.environment
        .lock()
        .await
        .insert(API_BASE.to_owned(), base);
    support::complete(&live.harness, support::chat(BODY))
        .await
        .unwrap();
    let requests = live.harness.requests().await;
    assert_eq!(requests[0].header("x-api-key"), Some(""));
    assert_eq!(requests[0].header("authorization"), None);
    assert_eq!(*live.reader.reads.lock().unwrap(), [API_KEY]);
}

#[tokio::test]
async fn live_no_key_and_no_token_is_the_missing_key_error() {
    let live = live_harness(&[API_KEY, AUTH_TOKEN], 0).await;
    let base = live.harness.base.clone();
    live.environment
        .lock()
        .await
        .insert(API_BASE.to_owned(), base);
    let result = support::complete(&live.harness, support::chat(BODY)).await;
    assert!(matches!(result, Err(OperationError::MissingApiKey)));
    assert_eq!(*live.reader.reads.lock().unwrap(), [API_KEY, AUTH_TOKEN]);
}

#[tokio::test]
async fn live_litellm_api_key_leaves_both_names_unasked() {
    let mut live = live_harness(&[API_KEY, AUTH_TOKEN], 1).await;
    live.reader.answers.lock().unwrap().extend([
        (API_KEY.to_owned(), "vault-key".to_owned()),
        (AUTH_TOKEN.to_owned(), "vault-token".to_owned()),
    ]);
    let runtime = live.harness.deployment.anthropic.as_mut().unwrap();
    Arc::get_mut(runtime).unwrap().bases.globals.api_key = Some(SecretString::from("sk-global"));
    let base = live.harness.base.clone();
    live.environment
        .lock()
        .await
        .insert(API_BASE.to_owned(), base);
    support::complete(&live.harness, support::chat(BODY))
        .await
        .unwrap();
    let requests = live.harness.requests().await;
    assert_eq!(requests[0].header("x-api-key"), Some("sk-global"));
    assert!(live.reader.reads.lock().unwrap().is_empty());
}

// optionally_handle_anthropic_oauth takes an OAuth bearer before get_api_key, and a plain bearer still reaches the manager
#[rstest]
#[case::oauth_bearer("Bearer sk-ant-oat01-live", &[])]
#[case::plain_bearer("Bearer plain-token", &[API_KEY])]
#[tokio::test]
async fn live_caller_authorization_decides_the_manager_read(
    #[case] authorization: &str,
    #[case] reads: &[&str],
) {
    let mut live = live_harness(&[API_KEY], 1).await;
    live.reader
        .answers
        .lock()
        .unwrap()
        .insert(API_KEY.to_owned(), "vault-key".to_owned());
    let base = live.harness.base.clone();
    live.environment
        .lock()
        .await
        .insert(API_BASE.to_owned(), base);
    let body = format!(
        r#"{{"model":"claude-3-haiku-20240307","messages":[{{"role":"user","content":"hi"}}],"extra_headers":{{"Authorization":"{authorization}"}}}}"#
    );
    support::complete(&live.harness, support::chat(&body))
        .await
        .unwrap();
    live.harness.requests().await;
    assert_eq!(*live.reader.reads.lock().unwrap(), reads);
}

// headers then extra_headers, in the order LiteLLM merges them, each carrying authorization under its own casing
fn two_casings(first_name: &str, first: &str, second_name: &str, second: &str) -> String {
    format!(
        r#"{{"model":"claude-3-haiku-20240307","messages":[{{"role":"user","content":"hi"}}],"headers":{{"{first_name}":"{first}"}},"extra_headers":{{"{second_name}":"{second}"}}}}"#
    )
}

// optionally_handle_anthropic_oauth pops every casing and sends the first OAuth bearer alone
#[rstest]
#[case::lower_first("authorization", "Authorization")]
#[case::upper_first("Authorization", "authorization")]
#[tokio::test]
async fn live_an_oauth_first_authorization_replaces_every_casing(
    #[case] first_name: &str,
    #[case] second_name: &str,
) {
    let mut live = live_harness(&[API_KEY], 1).await;
    let base = live.harness.base.clone();
    live.environment
        .lock()
        .await
        .insert(API_BASE.to_owned(), base);
    let body = two_casings(first_name, OAUTH, second_name, PLAIN);
    support::complete(&live.harness, support::chat(&body))
        .await
        .unwrap();
    let requests = live.harness.requests().await;
    assert_eq!(requests[0].header("authorization"), Some(OAUTH));
    assert_eq!(requests[0].header("x-api-key"), None);
    assert!(live.reader.reads.lock().unwrap().is_empty());
}

// LiteLLM would send both plain values upstream, and one header map carries one, so the call is refused naming the header
// the chat route answers this request error as a 400 carrying its message
#[rstest]
#[case::lower_first("authorization", "Authorization")]
#[case::upper_first("Authorization", "authorization")]
#[tokio::test]
async fn live_a_plain_first_authorization_beside_another_casing_is_refused(
    #[case] first_name: &str,
    #[case] second_name: &str,
) {
    let live = live_harness(&[API_KEY], 0).await;
    let body = two_casings(first_name, PLAIN, second_name, OAUTH);
    let Err(OperationError::Parameters {
        source: ParameterError::Encode { source },
    }) = support::complete(&live.harness, support::chat(&body)).await
    else {
        panic!("two authorization casings behind a plain bearer are a request error");
    };
    let message = source.to_string();
    assert!(message.contains("Authorization"), "{message}");
    assert!(!message.contains("plain-token"), "{message}");
    assert!(!message.contains("sk-ant-oat01-live"), "{message}");
    assert!(live.reader.reads.lock().unwrap().is_empty());
}
