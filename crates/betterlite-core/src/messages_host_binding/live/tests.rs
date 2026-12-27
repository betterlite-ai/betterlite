#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::sections::anthropic_credentials::DEFAULT_API_BASE;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};

use super::{AnthropicReads, SourceRequest, anthropic_settings, read_sources};
use crate::api::anthropic_beta_filter::Headers;
use crate::json_messages_policy::JsonMessagesPolicy;
use crate::messages_host_binding::{MessagesHostConfig, select_messages_host};

const KEY: &str = "ANTHROPIC_API_KEY";
const TOKEN: &str = "ANTHROPIC_AUTH_TOKEN";
const BASE: &str = "ANTHROPIC_API_BASE";
const URL: &str = "ANTHROPIC_BASE_URL";
const DEEPSEEK: &str = "DEEPSEEK_API_KEY";
const PRIMARY: &str = "DEEPSEEK_ANTHROPIC_API_BASE";
const FALLBACK: &str = "DEEPSEEK_API_BASE";
const TENCENT: &str = "TENCENT_API_KEY";
const MINIMAX: &str = "MINIMAX_API_KEY";
const EDEN: &str = "EDENAI_API_KEY";
const EDEN_BASE: &str = "EDENAI_API_BASE";

fn vault(answers: &[(&str, &str)]) -> (LiveSecrets, Arc<RecordingReader>) {
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend(
        answers
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    (secrets, reader)
}

const fn request(headers: &Headers) -> SourceRequest<'_> {
    SourceRequest {
        api_key: None,
        api_base: None,
        headers,
        global_api_key: None,
        use_bearer_for_custom_base: true,
    }
}

#[rstest]
#[case::absent(None, None, &[DEEPSEEK, PRIMARY, FALLBACK])]
#[case::empty(Some(""), Some(""), &[DEEPSEEK, PRIMARY, FALLBACK])]
#[case::key(Some("caller"), None, &[PRIMARY, FALLBACK])]
#[case::base(None, Some("https://call"), &[DEEPSEEK])]
#[case::both(Some("caller"), Some("https://call"), &[])]
#[tokio::test]
async fn live_deepseek_overrides(
    #[case] key: Option<&str>,
    #[case] base: Option<&str>,
    #[case] expected: &[&str],
) {
    let (secrets, reader) = vault(&[(DEEPSEEK, "host"), (PRIMARY, ""), (FALLBACK, "https://ds")]);
    let config = select_messages_host("deepseek").unwrap();
    let explicit = key.map(SecretString::from);
    let headers = Headers::new();
    let mut input = request(&headers);
    input.api_key = explicit.as_ref();
    input.api_base = base;
    let sources = read_sources(&secrets, &config, input).await.unwrap();
    assert_eq!(reader.reads.lock().unwrap().as_slice(), expected);
    assert_eq!(
        sources
            .host
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        expected.contains(&DEEPSEEK).then_some("host")
    );
    assert!(sources.host.api_base.is_none());
    assert_eq!(
        sources.host.fallback_api_base.as_deref(),
        expected.contains(&FALLBACK).then_some("https://ds")
    );
    assert!(sources.anthropic.api_key.is_none());
    assert!(sources.anthropic.auth_token.is_none());
    assert_eq!(sources.anthropic.api_base, DEFAULT_API_BASE);
}

#[tokio::test]
async fn live_deepseek_primary_base() {
    let (secrets, reader) = vault(&[(PRIMARY, "https://primary"), (KEY, "unrelated")]);
    let config = select_messages_host("deepseek").unwrap();
    let sources = read_sources(&secrets, &config, request(&Headers::new()))
        .await
        .unwrap();
    assert_eq!(*reader.reads.lock().unwrap(), [DEEPSEEK, PRIMARY]);
    assert!(sources.host.api_key.is_none());
    assert_eq!(sources.host.api_base.as_deref(), Some("https://primary"));
    assert!(sources.host.fallback_api_base.is_none());
    assert!(sources.anthropic.api_key.is_none());
}

#[rstest]
#[case::missing(None, None, None, &[TENCENT, KEY])]
#[case::global(None, Some("global"), None, &[TENCENT])]
#[case::host(Some("native"), None, None, &[TENCENT])]
#[case::key_header(None, None, Some("X-Api-Key"), &[TENCENT])]
#[case::auth_header(None, None, Some("AUTHORIZATION"), &[TENCENT])]
#[case::other(None, None, Some("x-other"), &[TENCENT, KEY])]
#[tokio::test]
async fn live_tencent_parent(
    #[case] native: Option<&str>,
    #[case] global: Option<&str>,
    #[case] header: Option<&str>,
    #[case] expected: &[&str],
) {
    let (secrets, reader) = vault(&[(KEY, "parent"), (TENCENT, native.unwrap_or_default())]);
    let global_key = global.map(SecretString::from);
    let config = select_messages_host("tencent").unwrap();
    let headers = header
        .into_iter()
        .map(|name| (name.to_owned(), String::new()))
        .collect();
    let mut input = request(&headers);
    input.global_api_key = global_key.as_ref();
    input.api_base = Some("https://call");
    let sources = read_sources(&secrets, &config, input).await.unwrap();
    assert_eq!(reader.reads.lock().unwrap().as_slice(), expected);
    assert_eq!(
        sources
            .host
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        native
    );
    assert_eq!(
        sources
            .anthropic
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        expected.contains(&KEY).then_some("parent")
    );
    assert!(sources.anthropic.use_bearer_for_custom_base);
    assert_eq!(sources.anthropic.api_base, DEFAULT_API_BASE);
}

#[rstest]
#[case::tencent("tencent", &[TENCENT, KEY, TOKEN, "TENCENT_ANTHROPIC_API_BASE", "TENCENT_API_BASE"])]
#[case::minimax("minimax", &[MINIMAX, KEY, TOKEN, "MINIMAX_API_BASE"])]
#[tokio::test]
async fn live_inherited_token_and_bases(#[case] provider: &str, #[case] expected: &[&str]) {
    let (secrets, reader) = vault(&[(TOKEN, "bearer"), ("TENCENT_API_BASE", "https://tc")]);
    let config = select_messages_host(provider).unwrap();
    let sources = read_sources(&secrets, &config, request(&Headers::new()))
        .await
        .unwrap();
    assert_eq!(reader.reads.lock().unwrap().as_slice(), expected);
    assert_eq!(
        sources.anthropic.auth_token.unwrap().expose_secret(),
        "bearer"
    );
    assert_eq!(
        sources.host.fallback_api_base.as_deref(),
        (provider == "tencent").then_some("https://tc")
    );
}

#[rstest]
#[case::missing(None, None, &[EDEN, EDEN_BASE])]
#[case::empty(Some(""), Some(""), &[EDEN, EDEN_BASE])]
#[case::global(None, Some("global"), &[EDEN_BASE])]
#[case::explicit(Some("explicit"), None, &[EDEN_BASE])]
#[tokio::test]
async fn live_eden_lookup(
    #[case] key: Option<&str>,
    #[case] global: Option<&str>,
    #[case] expected: &[&str],
) {
    let (secrets, reader) = vault(&[(EDEN, "eden"), (EDEN_BASE, "https://eden")]);
    let config = select_messages_host("edenai").unwrap();
    let explicit = key.map(SecretString::from);
    let global_key = global.map(SecretString::from);
    let headers = Headers::new();
    let mut input = request(&headers);
    input.api_base = Some("https://call");
    input.api_key = explicit.as_ref();
    input.global_api_key = global_key.as_ref();
    let sources = read_sources(&secrets, &config, input).await.unwrap();
    let answer = expected.contains(&EDEN).then_some("eden");
    assert_eq!(reader.reads.lock().unwrap().as_slice(), expected);
    assert_eq!(
        sources
            .eden
            .api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        answer
    );
    assert_eq!(
        sources
            .eden
            .global_api_key
            .as_ref()
            .map(ExposeSecret::expose_secret),
        global
    );
    assert_eq!(sources.eden.api_base.as_deref(), Some("https://eden"));
    assert_eq!(sources.lookup.get(EDEN).map(String::as_str), answer);
    assert_eq!(
        sources.lookup.get(EDEN_BASE).map(String::as_str),
        Some("https://eden")
    );
}

#[tokio::test]
async fn live_json_before_global() {
    let registry = JSONProviderRegistry::load();
    let descriptor = registry.get("cortecs").unwrap().clone();
    let config = MessagesHostConfig::Json(Box::new(JsonMessagesPolicy { descriptor }));
    let (secrets, reader) = vault(&[("CORTECS_API_KEY", "host")]);
    let global = SecretString::from("global");
    let headers = Headers::new();
    let mut input = request(&headers);
    input.global_api_key = Some(&global);
    let sources = read_sources(&secrets, &config, input).await.unwrap();
    assert_eq!(
        *reader.reads.lock().unwrap(),
        ["CORTECS_API_KEY", "CORTECS_API_BASE"]
    );
    assert_eq!(sources.lookup.get("CORTECS_API_KEY").unwrap(), "host");
    assert!(!sources.lookup.contains_key("CORTECS_API_BASE"));
}

#[rstest]
#[case::empty_key(&[(KEY, ""), (BASE, "https://first")], &[KEY, BASE], Some(""), None, "https://first")]
#[case::empty_token(&[(TOKEN, ""), (BASE, ""), (URL, "https://second")], &[KEY, TOKEN, BASE, URL], None, Some(""), "https://second")]
#[case::missing(&[], &[KEY, TOKEN, BASE, URL], None, None, DEFAULT_API_BASE)]
#[case::boolean(&[(KEY, "True"), (TOKEN, "False")], &[KEY, TOKEN, BASE, URL], None, None, DEFAULT_API_BASE)]
#[tokio::test]
async fn live_anthropic_chains(
    #[case] answers: &[(&str, &str)],
    #[case] expected: &[&str],
    #[case] key: Option<&str>,
    #[case] token: Option<&str>,
    #[case] base: &str,
) {
    let (secrets, reader) = vault(answers);
    let reads = AnthropicReads {
        key: true,
        base: true,
    };
    let settings = anthropic_settings(&secrets, reads).await.unwrap();
    assert_eq!(reader.reads.lock().unwrap().as_slice(), expected);
    assert_eq!(
        settings.api_key.as_ref().map(ExposeSecret::expose_secret),
        key
    );
    assert_eq!(
        settings
            .auth_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        token
    );
    assert_eq!(settings.api_base, base);
}

#[tokio::test]
async fn live_boolean_environment() {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::default(),
    };
    *secrets.environment.lock().await = BTreeMap::from([
        (KEY.to_owned(), "true".to_owned()),
        (TOKEN.to_owned(), "fallback".to_owned()),
    ]);
    let reads = AnthropicReads {
        key: true,
        base: false,
    };
    let settings = anthropic_settings(&secrets, reads).await.unwrap();
    assert!(settings.api_key.is_none());
    assert_eq!(settings.auth_token.unwrap().expose_secret(), "fallback");
    assert_eq!(settings.api_base, DEFAULT_API_BASE);
    assert!(!settings.use_bearer_for_custom_base);
}

#[tokio::test]
async fn live_outside_hosted_keys() {
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![KEY.to_owned()]),
        Arc::default(),
    );
    secrets
        .environment
        .lock()
        .await
        .insert(DEEPSEEK.to_owned(), "local".to_owned());
    let config = select_messages_host("deepseek").unwrap();
    let sources = read_sources(&secrets, &config, request(&Headers::new()))
        .await
        .unwrap();
    assert!(reader.reads.lock().unwrap().is_empty());
    assert_eq!(sources.host.api_key.unwrap().expose_secret(), "local");
}

#[tokio::test]
async fn live_eden_missing_key() {
    let (secrets, reader) = vault(&[(EDEN, ""), (EDEN_BASE, "False")]);
    let config = select_messages_host("edenai").unwrap();
    let sources = read_sources(&secrets, &config, request(&Headers::new()))
        .await
        .unwrap();
    assert_eq!(*reader.reads.lock().unwrap(), [EDEN, EDEN_BASE]);
    assert!(sources.eden.api_key.is_none());
    assert!(sources.eden.api_base.is_none());
    assert!(sources.lookup.is_empty());
}

#[tokio::test]
async fn live_passthrough_without_names() {
    let (secrets, reader) = vault(&[]);
    let config = MessagesHostConfig::OpenAiLike {
        cache_control_ttl: true,
    };
    let sources = read_sources(&secrets, &config, request(&Headers::new()))
        .await
        .unwrap();
    assert!(reader.reads.lock().unwrap().is_empty());
    assert!(sources.lookup.is_empty());
    assert!(sources.anthropic.api_key.is_none());
    assert_eq!(sources.anthropic.api_base, DEFAULT_API_BASE);
}

#[tokio::test]
async fn live_manager_miss_uses_environment() {
    let (secrets, reader) = vault(&[]);
    secrets
        .environment
        .lock()
        .await
        .insert(KEY.to_owned(), "local".to_owned());
    let reads = AnthropicReads {
        key: true,
        base: false,
    };
    let settings = anthropic_settings(&secrets, reads).await.unwrap();
    assert_eq!(settings.api_key.unwrap().expose_secret(), "local");
    assert_eq!(*reader.reads.lock().unwrap(), [KEY]);
}
