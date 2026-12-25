#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::anthropic_credentials::DEFAULT_API_BASE;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use tokio::sync::Mutex as AsyncMutex;

use super::{AnthropicReach, CallSources, SourcesRequest, anthropic_settings, read_sources};
use crate::api::anthropic_beta_filter::Headers;
use crate::messages_host_binding::select_messages_host;

// a live reader whose manager answers the given names and whose environment map holds the rest
struct Live {
    recording: Arc<RecordingReader>,
    secrets: LiveSecrets,
}

fn pairs(values: &[(&str, &str)]) -> BTreeMap<String, String> {
    values
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn live(answers: &[(&str, &str)], hosted: &[&str], environment: &[(&str, &str)]) -> Live {
    let recording = Arc::new(RecordingReader::default());
    recording.answers.lock().unwrap().extend(pairs(answers));
    let secrets = live_with_reader(
        Arc::clone(&recording),
        Some(hosted.iter().map(|name| (*name).to_owned()).collect()),
        Arc::new(AsyncMutex::new(pairs(environment))),
    );
    Live { recording, secrets }
}

impl Live {
    fn reads(&self) -> Vec<String> {
        self.recording.reads.lock().unwrap().clone()
    }
}

// the call values each case starts its chains from
struct Call {
    api_key: Option<SecretString>,
    api_base: Option<&'static str>,
    headers: Headers,
    global_api_key: Option<SecretString>,
}

fn call(api_key: Option<&str>, api_base: Option<&'static str>) -> Call {
    Call {
        api_key: api_key.map(|key| SecretString::from(key.to_owned())),
        api_base,
        headers: Headers::new(),
        global_api_key: None,
    }
}

async fn sources(live: &Live, provider: &str, values: &Call) -> CallSources {
    let config = select_messages_host(provider).expect("a messages host");
    let request = SourcesRequest {
        api_key: values.api_key.as_ref(),
        api_base: values.api_base,
        headers: &values.headers,
        global_api_key: values.global_api_key.as_ref(),
        use_bearer_for_custom_base: false,
    };
    read_sources(&live.secrets, &config, &request)
        .await
        .expect("the reads answer")
}

fn text(secret: Option<&SecretString>) -> Option<&str> {
    secret.map(ExposeSecret::expose_secret)
}

const DEEPSEEK_NAMES: [&str; 3] = [
    "DEEPSEEK_API_KEY",
    "DEEPSEEK_ANTHROPIC_API_BASE",
    "DEEPSEEK_API_BASE",
];
const ANTHROPIC_NAMES: [&str; 4] = [
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_API_BASE",
    "ANTHROPIC_BASE_URL",
];

#[tokio::test]
async fn live_deepseek_without_a_key_reads_its_key_name() {
    let reader = live(
        &[("DEEPSEEK_API_KEY", "vault-deepseek")],
        &DEEPSEEK_NAMES,
        &[],
    );
    let read = sources(
        &reader,
        "deepseek",
        &call(None, Some("https://call.example")),
    )
    .await;
    assert_eq!(text(read.host.api_key.as_ref()), Some("vault-deepseek"));
    assert_eq!(reader.reads(), ["DEEPSEEK_API_KEY"]);
    assert!(read.anthropic.api_key.is_none());
    assert_eq!(read.anthropic.api_base, DEFAULT_API_BASE);
}

#[tokio::test]
async fn live_deepseek_with_a_call_key_reads_no_key_name() {
    let reader = live(
        &[("DEEPSEEK_API_KEY", "vault-deepseek")],
        &DEEPSEEK_NAMES,
        &[],
    );
    let values = call(Some("call-key"), Some("https://call.example"));
    let read = sources(&reader, "deepseek", &values).await;
    assert!(read.host.api_key.is_none());
    assert!(reader.reads().is_empty());
}

#[rstest]
#[case::primary_set(&[("DEEPSEEK_ANTHROPIC_API_BASE", "https://primary.example")], &["DEEPSEEK_ANTHROPIC_API_BASE"], Some("https://primary.example"), None)]
#[case::primary_unset(&[("DEEPSEEK_API_BASE", "https://fallback.example")], &["DEEPSEEK_ANTHROPIC_API_BASE", "DEEPSEEK_API_BASE"], None, Some("https://fallback.example"))]
#[tokio::test]
async fn live_deepseek_reads_its_fallback_base_only_past_an_unset_base(
    #[case] answers: &[(&str, &str)],
    #[case] expected_reads: &[&str],
    #[case] base: Option<&str>,
    #[case] fallback: Option<&str>,
) {
    let reader = live(answers, &DEEPSEEK_NAMES, &[]);
    let read = sources(&reader, "deepseek", &call(Some("call-key"), None)).await;
    assert_eq!(read.host.api_base.as_deref(), base);
    assert_eq!(read.host.fallback_api_base.as_deref(), fallback);
    assert_eq!(reader.reads(), expected_reads);
}

#[rstest]
#[case::empty_call_base(Some(""))]
#[case::no_call_base(None)]
#[tokio::test]
async fn live_an_empty_call_base_reads_the_base_name(#[case] api_base: Option<&'static str>) {
    let reader = live(
        &[("DEEPSEEK_ANTHROPIC_API_BASE", "https://primary.example")],
        &DEEPSEEK_NAMES,
        &[],
    );
    let read = sources(&reader, "deepseek", &call(Some("call-key"), api_base)).await;
    assert_eq!(
        read.host.api_base.as_deref(),
        Some("https://primary.example")
    );
    assert_eq!(reader.reads(), ["DEEPSEEK_ANTHROPIC_API_BASE"]);
}

#[tokio::test]
async fn live_tencent_with_no_key_anywhere_reads_the_anthropic_key() {
    let hosted = [
        "TENCENT_API_KEY",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
    ];
    let reader = live(&[("ANTHROPIC_API_KEY", "vault-anthropic")], &hosted, &[]);
    let read = sources(
        &reader,
        "tencent",
        &call(None, Some("https://call.example")),
    )
    .await;
    assert!(read.host.api_key.is_none());
    assert_eq!(
        text(read.anthropic.api_key.as_ref()),
        Some("vault-anthropic")
    );
    assert!(read.anthropic.auth_token.is_none());
    assert_eq!(reader.reads(), ["TENCENT_API_KEY", "ANTHROPIC_API_KEY"]);
}

#[rstest]
#[case::global_key(true, &[])]
#[case::api_key_header(false, &[("X-Api-Key", "caller")])]
#[case::authorization_header(false, &[("authorization", "Bearer caller")])]
#[tokio::test]
async fn live_tencent_reads_no_anthropic_name_past_a_global_key_or_a_caller_credential(
    #[case] global: bool,
    #[case] headers: &[(&str, &str)],
) {
    let hosted = [
        "TENCENT_API_KEY",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_AUTH_TOKEN",
    ];
    let reader = live(&[("ANTHROPIC_API_KEY", "vault-anthropic")], &hosted, &[]);
    let mut values = call(None, Some("https://call.example"));
    values.headers = pairs(headers).into_iter().collect();
    values.global_api_key = global.then(|| SecretString::from("global-key"));
    let read = sources(&reader, "tencent", &values).await;
    assert!(read.anthropic.api_key.is_none());
    assert_eq!(reader.reads(), ["TENCENT_API_KEY"]);
}

#[tokio::test]
async fn live_minimax_reads_no_fallback_name() {
    let hosted = [
        "MINIMAX_API_KEY",
        "MINIMAX_API_BASE",
        "MINIMAX_ANTHROPIC_API_BASE",
    ];
    let reader = live(&[], &hosted, &[]);
    let read = sources(&reader, "minimax", &call(Some("call-key"), None)).await;
    assert!(read.host.api_base.is_none());
    assert!(read.host.fallback_api_base.is_none());
    assert_eq!(reader.reads(), ["MINIMAX_API_BASE"]);
}

#[rstest]
#[case::call_key(Some("call-key"), false, &["EDENAI_API_BASE"], None)]
#[case::global_key(None, true, &["EDENAI_API_BASE"], None)]
#[case::no_key(None, false, &["EDENAI_API_KEY", "EDENAI_API_BASE"], Some("vault-eden"))]
#[tokio::test]
async fn live_eden_reads_its_base_always_and_its_key_past_the_call_and_global_keys(
    #[case] api_key: Option<&str>,
    #[case] global: bool,
    #[case] expected_reads: &[&str],
    #[case] expected_key: Option<&str>,
) {
    let answers = [
        ("EDENAI_API_KEY", "vault-eden"),
        ("EDENAI_API_BASE", "https://eden.example"),
    ];
    let reader = live(&answers, &["EDENAI_API_KEY", "EDENAI_API_BASE"], &[]);
    let mut values = call(api_key, Some("https://call.example"));
    values.global_api_key = global.then(|| SecretString::from("global-key"));
    let read = sources(&reader, "edenai", &values).await;
    assert_eq!(reader.reads(), expected_reads);
    assert_eq!(text(read.eden.api_key.as_ref()), expected_key);
    assert_eq!(read.eden.api_base.as_deref(), Some("https://eden.example"));
    assert_eq!(
        read.lookup.get("EDENAI_API_BASE").map(String::as_str),
        Some("https://eden.example")
    );
    assert_eq!(
        read.lookup.get("EDENAI_API_KEY").map(String::as_str),
        expected_key
    );
    assert_eq!(
        text(read.eden.global_api_key.as_ref()),
        global.then_some("global-key")
    );
}

#[tokio::test]
async fn live_anthropic_settings_keep_an_empty_key_and_ask_for_no_token() {
    let reader = live(
        &[("ANTHROPIC_API_KEY", ""), ("ANTHROPIC_AUTH_TOKEN", "token")],
        &ANTHROPIC_NAMES,
        &[],
    );
    let settings = anthropic_settings(
        &reader.secrets,
        AnthropicReach {
            key: true,
            base: false,
        },
        false,
    )
    .await
    .unwrap();
    assert_eq!(text(settings.api_key.as_ref()), Some(""));
    assert!(settings.auth_token.is_none());
    assert_eq!(settings.api_base, DEFAULT_API_BASE);
    assert_eq!(reader.reads(), ["ANTHROPIC_API_KEY"]);
}

// with no manager the environment value goes through str_to_bool, so "true" is a boolean get_secret_str drops
#[tokio::test]
async fn live_anthropic_settings_read_a_true_environment_key_as_unset() {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(pairs(&[
            ("ANTHROPIC_API_KEY", "true"),
            ("ANTHROPIC_AUTH_TOKEN", "env-token"),
        ]))),
    };
    let settings = anthropic_settings(
        &secrets,
        AnthropicReach {
            key: true,
            base: false,
        },
        false,
    )
    .await
    .unwrap();
    assert!(settings.api_key.is_none());
    assert_eq!(text(settings.auth_token.as_ref()), Some("env-token"));
}

#[tokio::test]
async fn live_anthropic_settings_drop_a_boolean_manager_answer() {
    let reader = live(
        &[
            ("ANTHROPIC_API_KEY", "True"),
            ("ANTHROPIC_AUTH_TOKEN", "vault-token"),
        ],
        &ANTHROPIC_NAMES,
        &[],
    );
    let settings = anthropic_settings(
        &reader.secrets,
        AnthropicReach {
            key: true,
            base: false,
        },
        false,
    )
    .await
    .unwrap();
    assert!(settings.api_key.is_none());
    assert_eq!(text(settings.auth_token.as_ref()), Some("vault-token"));
    assert_eq!(
        reader.reads(),
        ["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]
    );
}

#[rstest]
#[case::base_set(&[("ANTHROPIC_API_BASE", "https://base.example"), ("ANTHROPIC_BASE_URL", "https://url.example")], true, &["ANTHROPIC_API_BASE"], "https://base.example")]
#[case::base_unset(&[("ANTHROPIC_BASE_URL", "https://url.example")], true, &["ANTHROPIC_API_BASE", "ANTHROPIC_BASE_URL"], "https://url.example")]
#[case::neither_set(&[], true, &["ANTHROPIC_API_BASE", "ANTHROPIC_BASE_URL"], DEFAULT_API_BASE)]
#[case::base_not_reached(&[("ANTHROPIC_API_BASE", "https://base.example")], false, &[], DEFAULT_API_BASE)]
#[tokio::test]
async fn live_anthropic_settings_ask_for_the_base_url_only_past_an_unset_base(
    #[case] answers: &[(&str, &str)],
    #[case] base: bool,
    #[case] expected_reads: &[&str],
    #[case] expected_base: &str,
) {
    let reader = live(answers, &ANTHROPIC_NAMES, &[]);
    let settings = anthropic_settings(&reader.secrets, AnthropicReach { key: false, base }, false)
        .await
        .unwrap();
    assert_eq!(settings.api_base, expected_base);
    assert!(settings.api_key.is_none());
    assert_eq!(reader.reads(), expected_reads);
}

#[tokio::test]
async fn live_a_name_outside_the_hosted_keys_answers_the_environment_map() {
    let reader = live(
        &[("DEEPSEEK_API_KEY", "vault-deepseek")],
        &["ANTHROPIC_API_KEY"],
        &[("DEEPSEEK_API_KEY", "map-deepseek")],
    );
    let read = sources(
        &reader,
        "deepseek",
        &call(None, Some("https://call.example")),
    )
    .await;
    assert_eq!(text(read.host.api_key.as_ref()), Some("map-deepseek"));
    assert!(reader.reads().is_empty());
}
