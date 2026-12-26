#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::{Config, ProxyTrust};
use betterlite_http::proxy::ProxiedClient;
use betterlite_openai::chatgpt::login::DeviceDisplay as _;
use betterlite_openai::chatgpt::token_store::{Clock as _, StoreError};
use betterlite_openai::copilot::device_auth::error::DeviceAuthError;
use betterlite_openai::copilot::device_auth::output::StreamOutput;
use rust_decimal::Decimal;
use secrecy::{ExposeSecret as _, SecretString};

use super::{ChatGptDisplay, SubscriptionRuntime, SystemClock};

// 2100-01-01T00:00:00Z, far past any test run
const EXPIRES_AT: i64 = 4_102_444_800;
const TOKEN: &str = "subscription-secret-token";

fn client() -> ProxiedClient {
    let policy = Arc::new(
        ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).expect("a proxy policy"),
    );
    ProxiedClient::outbound(&policy).expect("a proxied client")
}

fn config(chatgpt_dir: &Path, copilot_dir: &Path) -> Config {
    let lookup = BTreeMap::from([
        (
            String::from("CHATGPT_TOKEN_DIR"),
            chatgpt_dir.to_str().expect("a UTF-8 path").to_owned(),
        ),
        (
            String::from("GITHUB_COPILOT_TOKEN_DIR"),
            copilot_dir.to_str().expect("a UTF-8 path").to_owned(),
        ),
    ]);
    ConfigLoader { lookup }.load("{}").expect("an empty config")
}

fn subscription_runtime(root: &Path) -> SubscriptionRuntime {
    SubscriptionRuntime::new(
        &config(&root.join("chatgpt"), &root.join("copilot")),
        &client(),
        Arc::default(),
    )
}

fn auth_record(token: &str) -> String {
    format!(
        "{{\"access_token\": \"{token}\", \"refresh_token\": \"refresh-token\", \"expires_at\": {EXPIRES_AT}}}"
    )
}

fn api_key_record(token: &str) -> String {
    format!(
        "{{\"token\": \"{token}\", \"expires_at\": {EXPIRES_AT}, \"endpoints\": {{\"api\": \"https://api.githubcopilot.example\"}}}}"
    )
}

#[tokio::test]
async fn each_chatgpt_login_reads_the_auth_file_again() {
    let root = tempfile::tempdir().expect("a temp dir");
    let runtime = subscription_runtime(root.path());
    let auth_file = root.path().join("chatgpt/auth.json");

    fs::create_dir_all(root.path().join("chatgpt")).expect("the ChatGPT token dir");
    fs::write(&auth_file, auth_record("first-chatgpt-token")).expect("the first auth file");
    let mut login = runtime.chatgpt_login().expect("the first login");
    let token = login.get_access_token().await.expect("the first token");
    assert_eq!(token.expose_secret(), "first-chatgpt-token");

    fs::write(&auth_file, auth_record("second-chatgpt-token")).expect("the second auth file");
    let mut second_login = runtime.chatgpt_login().expect("the second login");
    let second_token = second_login
        .get_access_token()
        .await
        .expect("the second token");
    assert_eq!(second_token.expose_secret(), "second-chatgpt-token");
}

#[tokio::test]
async fn each_copilot_authenticator_reads_the_api_key_file_again() {
    let root = tempfile::tempdir().expect("a temp dir");
    let runtime = subscription_runtime(root.path());
    let api_key_file = root.path().join("copilot/api-key.json");

    fs::create_dir_all(root.path().join("copilot")).expect("the Copilot token dir");
    fs::write(&api_key_file, api_key_record("first-copilot-token")).expect("the first key file");
    let mut authenticator = runtime
        .copilot_authenticator()
        .expect("the first authenticator");
    let key = authenticator.get_api_key().await.expect("the first key");
    assert_eq!(
        key.expect("a stored key").expose_secret(),
        "first-copilot-token"
    );

    fs::write(&api_key_file, api_key_record("second-copilot-token")).expect("the second key file");
    let mut second_authenticator = runtime
        .copilot_authenticator()
        .expect("the second authenticator");
    let second_key = second_authenticator
        .get_api_key()
        .await
        .expect("the second key");
    assert_eq!(
        second_key.expect("a stored key").expose_secret(),
        "second-copilot-token"
    );
}

#[test]
fn a_token_directory_that_cannot_be_created_fails_the_call_not_new() {
    let root = tempfile::tempdir().expect("a temp dir");
    let blocker = root.path().join("blocked");
    fs::write(
        &blocker,
        b"a regular file, so its child cannot be a directory",
    )
    .expect("the blocker");

    // new() itself must succeed: building the runtime at startup never touches a token directory
    let runtime = SubscriptionRuntime::new(
        &config(&blocker.join("chatgpt"), &blocker.join("copilot")),
        &client(),
        Arc::default(),
    );

    assert!(matches!(
        runtime.chatgpt_login(),
        Err(StoreError::Directory(_))
    ));
    assert!(matches!(
        runtime.copilot_authenticator(),
        Err(DeviceAuthError::TokenDirectory(_))
    ));
}

#[test]
fn debug_text_carries_no_token() {
    let root = tempfile::tempdir().expect("a temp dir");
    let runtime = subscription_runtime(root.path());
    let authenticator = runtime.copilot_authenticator().expect("an authenticator");
    fs::create_dir_all(root.path().join("chatgpt")).expect("the ChatGPT token dir");
    fs::write(root.path().join("chatgpt/auth.json"), auth_record(TOKEN)).expect("the auth file");
    fs::write(
        root.path().join("copilot/api-key.json"),
        api_key_record(TOKEN),
    )
    .expect("the key file");

    let runtime_debug = format!("{runtime:?}");
    // the impl names its sections and still carries no token
    assert!(
        runtime_debug.contains("SubscriptionRuntime"),
        "{runtime_debug}"
    );
    assert!(
        runtime_debug.contains("experimental_handler"),
        "{runtime_debug}"
    );
    assert!(!runtime_debug.contains(TOKEN), "{runtime_debug}");
    let authenticator_debug = format!("{authenticator:?}");
    assert!(!authenticator_debug.contains(TOKEN));
}

#[test]
fn the_system_clock_reads_the_current_epoch_time() {
    let now = SystemClock.now();
    // 2023-11-14T22:13:20Z; a clock stuck at zero is far behind it
    assert!(now > Decimal::from(1_700_000_000_i64), "{now}");
}

#[test]
fn the_system_clock_sleeps_for_the_duration() {
    let mut clock = SystemClock;
    let started = Instant::now();
    clock.sleep(Duration::from_millis(20));
    assert!(started.elapsed() >= Duration::from_millis(10));
}

#[test]
fn the_chatgpt_display_prints_the_login_instructions() {
    let mut display = ChatGptDisplay {
        output: StreamOutput { writer: Vec::new() },
    };
    display.show(
        "https://chatgpt.example/device",
        &SecretString::from(String::from("device-user-code")),
    );
    let printed = String::from_utf8(display.output.writer).expect("the printed instructions");
    assert!(
        printed.contains("https://chatgpt.example/device"),
        "{printed}"
    );
    assert!(printed.contains("device-user-code"), "{printed}");
    assert!(printed.contains("Never share this code"), "{printed}");
}

// LiteLLM reads litellm.api_key and litellm.xai_key from the loaded settings, never from a second environment read
#[test]
fn runtime_loads_the_xai_account() {
    let lookup = BTreeMap::from([
        (String::from("XAI_API_KEY"), String::from("env-key")),
        (
            String::from("XAI_OAUTH_API_BASE"),
            String::from("https://oauth.example/v1"),
        ),
    ]);
    let config = ConfigLoader { lookup }
        .load("litellm_settings:\n  api_key: generic-key\n  xai_key: module-key\n")
        .expect("a config with xAI keys");
    let runtime = SubscriptionRuntime::new(&config, &client(), Arc::default());
    let identity = &runtime.xai_account.identity;
    let generic = identity
        .generic_api_key
        .as_ref()
        .map(SecretString::expose_secret);
    assert_eq!(generic, Some("generic-key"));
    let module = identity.xai_key.as_ref().map(SecretString::expose_secret);
    assert_eq!(module, Some("module-key"));
    let environment = identity
        .environment_key
        .as_ref()
        .map(SecretString::expose_secret);
    assert_eq!(environment, Some("env-key"));
    assert_eq!(
        runtime.xai_account.oauth.api_base,
        "https://oauth.example/v1"
    );
}
