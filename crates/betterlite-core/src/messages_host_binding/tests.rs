#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, ready};
use std::iter::once;
use std::sync::Arc;
use std::time::Duration;

use betterlite_anthropic::anthropic_capability_catalog::OptionalParams;
use betterlite_anthropic::anthropic_capability_catalog::thinking::ThinkingError;
use betterlite_anthropic::capabilities::reasoning::ReasoningEffortError;
use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_anthropic::request::BillingHeader;
use betterlite_config::sections::native_messages_hosts_settings::Settings as HostSettings;
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::edenai_common::EdenAiEnv;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use secrecy::SecretString;
use serde_json::Number;
use tokio::sync::Mutex as AsyncMutex;

use super::live::{HostEnvironment, SourceRequest, read_sources};
use super::{
    MessagesHostCall, MessagesHostConfig, MessagesHostReply, MessagesHostSelector,
    MessagesHostSources, MessagesHostStream, select_messages_host,
};
use crate::api::anthropic_beta_filter::Headers;
use crate::api::api_boundaries::ApiLimits;
use crate::api::messages_native_call::MessagesConfigSelector as _;
use crate::api::messages_native_transform::capabilities::{
    LegacyShapes, Thinking, ThinkingCapabilities,
};

mod pass_through;

const INIT: &str = r#"{"model":"claude-sonnet-4-5","call_type":"completion","start_time":"2026-01-01T00:00:00+00:00","litellm_call_id":"call-1","function_id":"fn-1","litellm_trace_id":"trace-1"}"#;
const REPLY: &str = r#"{"id":"msg_1","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[{"type":"text","text":"hello"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":3,"output_tokens":2}}"#;
const COSTLY_REPLY: &str =
    r#"{"id":"msg_1","type":"message","content":[{"type":"text","text":"hi"}],"cost":0.25}"#;

// the cases send no thinking params, so every capability question answers no
struct NoCapabilities;

impl ThinkingCapabilities for NoCapabilities {
    fn supports(
        &mut self,
        _model: &str,
        _key: &str,
        _provider: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }

    fn map_effort<'seam>(
        &'seam mut self,
        _model: &'seam str,
        _effort: &'seam str,
        _provider: &'seam str,
    ) -> impl Future<Output = Result<Option<Thinking>, ReasoningEffortError>> + Send + 'seam {
        ready(Ok(None))
    }

    fn validate_effort(
        &mut self,
        _model: &str,
        _effort: Option<&str>,
        _provider: &str,
    ) -> impl Future<Output = Option<String>> + Send {
        ready(None)
    }

    fn supports_effort_param(
        &mut self,
        _model: &str,
        _provider: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }

    fn drop_disabled_thinking(
        &mut self,
        _model: &str,
        _params: &mut OptionalParams,
        _provider: &str,
    ) -> impl Future<Output = bool> + Send {
        ready(false)
    }

    fn translate_legacy_thinking<'seam>(
        &'seam mut self,
        _request: &'seam mut LegacyShapes<'seam>,
    ) -> impl Future<Output = Result<(), ThinkingError>> + Send + 'seam {
        ready(Ok(()))
    }
}

struct Fixture {
    environment: BTreeMap<String, String>,
    hosts: HostSettings,
    host: HostEnvironment,
    anthropic: AnthropicSettings,
    eden: EdenAiEnv,
    model: String,
    messages: Vec<Json>,
    optional_params: Object,
    api_base: Option<String>,
    api_key: Option<SecretString>,
}

impl Fixture {
    fn call(&self) -> MessagesHostCall<'_> {
        MessagesHostCall {
            model: &self.model,
            messages: &self.messages,
            optional_params: &self.optional_params,
            api_base: self.api_base.as_deref(),
            api_key: self.api_key.as_ref(),
            sources: MessagesHostSources {
                hosts: &self.hosts,
                host: &self.host,
                anthropic: &self.anthropic,
                eden: &self.eden,
                lookup: &self.environment,
            },
        }
    }
}

fn fixture(environment: BTreeMap<String, String>) -> Fixture {
    Fixture {
        hosts: HostSettings::default(),
        host: HostEnvironment::default(),
        eden: EdenAiEnv::default(),
        environment,
        anthropic: AnthropicSettings::default(),
        model: String::from("claude-sonnet-4-5"),
        messages: user_messages(),
        optional_params: maximum_tokens(32),
        api_base: None,
        api_key: None,
    }
}

fn environment_of(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn header_map(pairs: &[(&str, &str)]) -> Headers {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn secret_key(text: &str) -> SecretString {
    SecretString::from(text.to_owned())
}

fn user_messages() -> Vec<Json> {
    vec![Json::Object(
        [
            (String::from("role"), Json::Text(String::from("user"))),
            (String::from("content"), Json::Text(String::from("hello"))),
        ]
        .into_iter()
        .collect(),
    )]
}

fn maximum_tokens(limit: i64) -> Object {
    once((
        String::from("max_tokens"),
        Json::Number(Number::from(limit)),
    ))
    .collect()
}

fn tool(kind: &str, name: &str) -> Object {
    [
        (String::from("type"), Json::Text(String::from(kind))),
        (String::from("name"), Json::Text(String::from(name))),
    ]
    .into_iter()
    .collect()
}

fn custom_tool_request() -> Object {
    let mut parameters = maximum_tokens(32);
    parameters.insert(
        String::from("tools"),
        Json::List(vec![
            Json::Object(tool("custom", "run")),
            Json::Object(tool("web_search_20250305", "search")),
        ]),
    );
    parameters
}

fn cached_system_request() -> Object {
    let mut parameters = maximum_tokens(32);
    parameters.insert(
        String::from("system"),
        Json::List(vec![Json::Object(
            [
                (String::from("type"), Json::Text(String::from("text"))),
                (String::from("text"), Json::Text(String::from("be brief"))),
                (
                    String::from("cache_control"),
                    Json::Object(
                        [
                            (String::from("type"), Json::Text(String::from("ephemeral"))),
                            (String::from("ttl"), Json::Text(String::from("1h"))),
                        ]
                        .into_iter()
                        .collect(),
                    ),
                ),
            ]
            .into_iter()
            .collect(),
        )]),
    );
    parameters
}

fn logging_state() -> LoggingState {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    LoggingState::new(
        serde_json::from_str::<LoggingInit>(INIT).unwrap(),
        CorrelationSetup {
            context: &mut CorrelationContext::default(),
            settings: CorrelationSettings::default(),
        },
        &redactor,
        || String::from("trace"),
        Duration::default,
    )
    .unwrap()
}

async fn live_fixture(provider: &str, environment: BTreeMap<String, String>) -> Fixture {
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(environment)),
    };
    let config = select_messages_host(provider).unwrap();
    let input = SourceRequest {
        api_key: None,
        api_base: None,
        headers: &Headers::new(),
        global_api_key: None,
        use_bearer_for_custom_base: false,
    };
    let sources = read_sources(&secrets, &config, input).await.unwrap();
    let mut result = fixture(sources.lookup);
    result.host = sources.host;
    result.eden = sources.eden;
    result.anthropic = sources.anthropic;
    result
}

#[rstest]
#[case::deepseek("deepseek", "DeepSeekAnthropicMessagesConfig")]
#[case::tencent("tencent", "TencentAnthropicMessagesConfig")]
#[case::minimax("minimax", "MinimaxMessagesConfig")]
#[case::edenai("edenai", "EdenAIAnthropicMessagesConfig")]
fn selects_the_four_messages_hosts(#[case] provider: &str, #[case] class: &str) {
    let selected = select_messages_host(provider);
    assert_eq!(selected.map(|config| config.class_name()), Some(class));
}

#[rstest]
#[case::deepseek("deepseek", ProviderId::Deepseek)]
#[case::tencent("tencent", ProviderId::Tencent)]
#[case::minimax("minimax", ProviderId::Minimax)]
#[case::edenai("edenai", ProviderId::Edenai)]
fn a_selected_host_carries_its_provider_slug(#[case] provider: &str, #[case] expected: ProviderId) {
    let config: MessagesHostConfig = select_messages_host(provider).unwrap();
    assert_eq!(config.provider(), expected);
}

#[rstest]
#[case::anthropic("anthropic")]
#[case::bedrock("bedrock")]
#[case::vertex_ai("vertex_ai")]
#[case::azure_ai("azure_ai")]
#[case::github_copilot("github_copilot")]
#[case::openai("openai")]
#[case::meta("meta")]
#[case::uppercase_slug("DeepSeek")]
#[case::unknown("no-such-provider")]
fn selects_nothing_for_every_other_provider(#[case] provider: &str) {
    assert!(select_messages_host(provider).is_none());
}

#[rstest]
#[case::deepseek("deepseek", "claude-sonnet-4-5")]
#[case::deepseek_empty_model("deepseek", "")]
#[case::tencent("tencent", "hunyuan-turbos")]
#[case::minimax("minimax", "MiniMax-M2.1")]
#[case::edenai("edenai", "google/gemini-2.5-pro")]
fn the_selector_ignores_the_model(#[case] provider: &str, #[case] model: &str) {
    let selected = MessagesHostSelector.select(provider, model);
    assert_eq!(
        selected.map(|config| config.class_name()),
        select_messages_host(provider).map(|config| config.class_name())
    );
}

#[rstest]
#[case::anthropic("anthropic", "claude-sonnet-4-5")]
#[case::openai("openai", "gpt-5")]
fn the_selector_leaves_other_providers_unselected(#[case] provider: &str, #[case] model: &str) {
    assert!(MessagesHostSelector.select(provider, model).is_none());
}

#[rstest]
#[case::deepseek("deepseek", "DeepSeekAnthropicMessagesConfig", true)]
#[case::tencent("tencent", "TencentAnthropicMessagesConfig", true)]
#[case::minimax("minimax", "MinimaxMessagesConfig", true)]
#[case::edenai("edenai", "EdenAIAnthropicMessagesConfig", false)]
fn the_config_names_its_class_and_beta_filtering(
    #[case] provider: &str,
    #[case] class: &str,
    #[case] filters_beta: bool,
) {
    let config = select_messages_host(provider).unwrap();
    assert_eq!(config.class_name(), class);
    assert_eq!(config.filters_beta_headers(), filters_beta);
    assert_eq!(config.billing_header(), BillingHeader::Strip);
    assert_eq!(
        config.stream_iterator(),
        MessagesHostStream::InheritedAnthropicSse
    );
}

#[rstest]
#[case::deepseek("deepseek", "DEEPSEEK_API_KEY")]
#[case::tencent("tencent", "TENCENT_API_KEY")]
#[case::minimax("minimax", "MINIMAX_API_KEY")]
#[tokio::test]
async fn each_native_host_reads_its_own_environment_variable(
    #[case] provider: &str,
    #[case] variable: &str,
) {
    let fixture = live_fixture(provider, environment_of(&[(variable, "from-environment")])).await;
    let config = select_messages_host(provider).unwrap();
    let resolved = config.api_key(&fixture.call()).unwrap();
    assert_eq!(
        resolved.map(|value| value.expose_secret().to_owned()),
        Some(String::from("from-environment"))
    );
}

#[rstest]
#[case::explicit_wins(
    Some("explicit"),
    Some("environment"),
    Some("global"),
    Some("explicit")
)]
#[case::environment_fills_in(None, Some("environment"), Some("global"), Some("environment"))]
#[case::an_empty_explicit_key_falls_through(
    Some(""),
    Some("environment"),
    None,
    Some("environment")
)]
#[case::global_is_the_last_fallback(None, Some(""), Some("global"), Some("global"))]
#[case::no_key_at_all(None, None, None, None)]
fn the_native_hosts_resolve_the_key_explicit_environment_global(
    #[values("deepseek", "tencent", "minimax")] provider: &str,
    #[case] explicit: Option<&str>,
    #[case] environment_key: Option<&str>,
    #[case] global: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let mut fixture = fixture(BTreeMap::new());
    fixture.api_key = explicit.map(secret_key);
    fixture.hosts.global_api_key = global.map(secret_key);
    fixture.host.api_key = environment_key.map(secret_key);
    let config = select_messages_host(provider).unwrap();
    let resolved = config.api_key(&fixture.call()).unwrap();
    assert_eq!(
        resolved.map(|value| value.expose_secret().to_owned()),
        expected.map(str::to_owned)
    );
}

#[rstest]
#[case::explicit(Some("explicit"), Some("global"), &[("EDENAI_API_KEY", "environment")], "explicit")]
#[case::global(None, Some("global"), &[("EDENAI_API_KEY", "environment")], "global")]
#[case::environment(None, None, &[("EDENAI_API_KEY", "environment")], "environment")]
#[tokio::test]
async fn eden_resolves_the_key_explicit_then_global_then_environment(
    #[case] explicit: Option<&str>,
    #[case] global: Option<&str>,
    #[case] environment: &[(&str, &str)],
    #[case] expected: &str,
) {
    let mut fixture = live_fixture("edenai", environment_of(environment)).await;
    fixture.api_key = explicit.map(secret_key);
    fixture.eden.global_api_key = global.map(secret_key);
    let config = select_messages_host("edenai").unwrap();
    let key = config.api_key(&fixture.call()).unwrap();
    assert_eq!(
        key.expect("every case sets a key").expose_secret(),
        expected
    );
}

#[test]
fn eden_without_a_key_is_the_missing_key_authentication_error() {
    let fixture = fixture(BTreeMap::new());
    let config = select_messages_host("edenai").unwrap();
    let error = config.api_key(&fixture.call()).unwrap_err();
    assert_eq!(error.status_code(), Some(401));
    assert_eq!(error.class_name(), "AuthenticationError");
    assert_eq!(
        error.to_string(),
        "Missing Eden AI API key: set EDENAI_API_KEY or pass api_key"
    );
}

#[tokio::test]
async fn live_prepared_host() {
    let fixture = live_fixture(
        "deepseek",
        environment_of(&[
            ("DEEPSEEK_API_KEY", "managed"),
            ("DEEPSEEK_ANTHROPIC_API_BASE", "https://managed.example"),
        ]),
    )
    .await;
    let config = select_messages_host("deepseek").unwrap();
    let prepared = fixture
        .call()
        .prepare(&config, Headers::new(), &mut NoCapabilities)
        .await
        .unwrap();
    assert_eq!(
        prepared
            .environment
            .headers
            .get("x-api-key")
            .map(String::as_str),
        Some("managed")
    );
    assert!(prepared.environment.api_base.is_none());
    assert_eq!(
        prepared.url,
        "https://managed.example/anthropic/v1/messages"
    );
    assert_eq!(
        prepared.body.get("model").and_then(Json::as_str),
        Some(fixture.model.as_str())
    );
}

#[tokio::test]
async fn deepseek_validate_adds_the_key_and_the_anthropic_headers() {
    let fixture = live_fixture(
        "deepseek",
        environment_of(&[("DEEPSEEK_API_KEY", "ds-key")]),
    )
    .await;
    let config = select_messages_host("deepseek").unwrap();
    let prepared = config
        .validate_environment(&fixture.call(), Headers::new())
        .unwrap();
    assert_eq!(
        prepared.headers,
        header_map(&[
            ("x-api-key", "ds-key"),
            ("anthropic-version", "2023-06-01"),
            ("content-type", "application/json"),
        ])
    );
    assert_eq!(prepared.api_base, None);
}

#[test]
fn deepseek_without_a_key_still_prepares_the_request() {
    let fixture = fixture(BTreeMap::new());
    let config = select_messages_host("deepseek").unwrap();
    let prepared = config
        .validate_environment(&fixture.call(), Headers::new())
        .unwrap();
    assert_eq!(
        prepared.headers,
        header_map(&[
            ("anthropic-version", "2023-06-01"),
            ("content-type", "application/json"),
        ])
    );
}

#[tokio::test]
async fn deepseek_reads_a_caller_credential_case_sensitively() {
    let fixture = live_fixture(
        "deepseek",
        environment_of(&[("DEEPSEEK_API_KEY", "ds-key")]),
    )
    .await;
    let config = select_messages_host("deepseek").unwrap();
    let prepared = config
        .validate_environment(
            &fixture.call(),
            header_map(&[("X-Api-Key", "caller-key"), ("Authorization", "Bearer own")]),
        )
        .unwrap();
    assert_eq!(
        prepared.headers.get("X-Api-Key").map(String::as_str),
        Some("caller-key")
    );
    assert_eq!(
        prepared.headers.get("Authorization").map(String::as_str),
        Some("Bearer own")
    );
    assert_eq!(
        prepared.headers.get("x-api-key").map(String::as_str),
        Some("ds-key")
    );
}

#[rstest]
#[case::tencent("tencent", "TENCENT_API_KEY")]
#[case::minimax("minimax", "MINIMAX_API_KEY")]
#[tokio::test]
async fn tencent_and_minimax_validate_inherit_the_parent_headers(
    #[case] provider: &str,
    #[case] variable: &str,
) {
    let fixture = live_fixture(provider, environment_of(&[(variable, "host-key")])).await;
    let config = select_messages_host(provider).unwrap();
    let prepared = config
        .validate_environment(&fixture.call(), Headers::new())
        .unwrap();
    assert_eq!(
        prepared.headers,
        header_map(&[
            ("x-api-key", "host-key"),
            ("anthropic-version", "2023-06-01"),
            ("content-type", "application/json"),
        ])
    );
}

#[rstest]
#[case::tencent("tencent")]
#[case::minimax("minimax")]
fn tencent_and_minimax_without_a_key_are_the_authentication_error(#[case] provider: &str) {
    let fixture = fixture(BTreeMap::new());
    let config = select_messages_host(provider).unwrap();
    let error = config
        .validate_environment(&fixture.call(), Headers::new())
        .unwrap_err();
    assert_eq!(error.status_code(), Some(401));
    assert_eq!(error.class_name(), "AuthenticationError");
}

#[test]
fn tencent_and_minimax_read_a_caller_credential_case_insensitively() {
    let fixture = fixture(BTreeMap::new());
    let config = select_messages_host("tencent").unwrap();
    let prepared = config
        .validate_environment(&fixture.call(), header_map(&[("X-API-KEY", "caller-key")]))
        .unwrap();
    assert_eq!(
        prepared.headers.get("X-API-KEY").map(String::as_str),
        Some("caller-key")
    );
    assert_eq!(prepared.headers.get("x-api-key"), None);
    assert_eq!(prepared.headers.get("authorization"), None);
}

#[tokio::test]
async fn eden_validate_adds_the_bearer_and_default_headers() {
    let fixture = live_fixture("edenai", environment_of(&[("EDENAI_API_KEY", "eden-key")])).await;
    let config = select_messages_host("edenai").unwrap();
    let prepared = config
        .validate_environment(&fixture.call(), Headers::new())
        .unwrap();
    assert_eq!(
        prepared.headers,
        header_map(&[
            ("authorization", "Bearer eden-key"),
            ("anthropic-version", "2023-06-01"),
            ("content-type", "application/json"),
        ])
    );
}

#[tokio::test]
async fn eden_validate_keeps_a_caller_credential_spelled_in_another_case() {
    let fixture = live_fixture("edenai", environment_of(&[("EDENAI_API_KEY", "eden-key")])).await;
    let config = select_messages_host("edenai").unwrap();
    let prepared = config
        .validate_environment(&fixture.call(), header_map(&[("X-API-KEY", "caller-key")]))
        .unwrap();
    assert_eq!(
        prepared.headers.get("X-API-KEY").map(String::as_str),
        Some("caller-key")
    );
    assert_eq!(prepared.headers.get("authorization"), None);
    assert_eq!(
        prepared
            .headers
            .get("anthropic-version")
            .map(String::as_str),
        Some("2023-06-01")
    );
}

#[test]
fn eden_validate_without_a_key_is_the_authentication_error() {
    let fixture = fixture(BTreeMap::new());
    let config = select_messages_host("edenai").unwrap();
    let error = config
        .validate_environment(&fixture.call(), Headers::new())
        .unwrap_err();
    assert_eq!(error.status_code(), Some(401));
    assert_eq!(error.class_name(), "AuthenticationError");
}

#[rstest]
#[case::deepseek("deepseek")]
#[case::tencent("tencent")]
#[case::minimax("minimax")]
#[case::edenai("edenai")]
fn validate_returns_the_callers_api_base_unchanged(#[case] provider: &str) {
    let mut fixture = fixture(BTreeMap::new());
    fixture.api_key = Some(secret_key("explicit-key"));
    fixture.api_base = Some(String::from("https://gateway.example/v1"));
    let config = select_messages_host(provider).unwrap();
    let prepared = config
        .validate_environment(&fixture.call(), Headers::new())
        .unwrap();
    assert_eq!(
        prepared.api_base.as_deref(),
        Some("https://gateway.example/v1")
    );
}

#[rstest]
#[case::deepseek("deepseek", "https://api.deepseek.com/anthropic/v1/messages")]
#[case::tencent("tencent", "https://tokenhub-intl.tencentcloudmaas.com/v1/messages")]
#[case::minimax("minimax", "https://api.minimax.io/anthropic/v1/messages")]
#[case::edenai("edenai", "https://api.edenai.run/v3/v1/messages")]
fn each_host_completes_its_default_messages_url(#[case] provider: &str, #[case] expected: &str) {
    let fixture = fixture(BTreeMap::new());
    let config = select_messages_host(provider).unwrap();
    assert_eq!(
        config.complete_url(&fixture.call(), None).unwrap(),
        expected
    );
}

#[rstest]
#[case::deepseek_adds_the_anthropic_segment(
    "deepseek",
    "https://api.deepseek.com/v1",
    "https://api.deepseek.com/anthropic/v1/messages"
)]
#[case::tencent_drops_the_chat_path(
    "tencent",
    "https://tokenhub.example/v1/chat/completions",
    "https://tokenhub.example/v1/messages"
)]
#[case::minimax_doubles_an_existing_version(
    "minimax",
    "https://api.minimax.io/anthropic/v1",
    "https://api.minimax.io/anthropic/v1/v1/messages"
)]
#[case::eden_drops_one_version_segment(
    "edenai",
    "https://api.edenai.run/v3/v1",
    "https://api.edenai.run/v3/v1/messages"
)]
fn a_caller_base_is_rewritten_into_the_messages_path(
    #[case] provider: &str,
    #[case] base: &str,
    #[case] expected: &str,
) {
    let mut fixture = fixture(BTreeMap::new());
    fixture.api_base = Some(String::from(base));
    let config = select_messages_host(provider).unwrap();
    let url = config
        .complete_url(&fixture.call(), fixture.api_base.as_deref())
        .unwrap();
    assert_eq!(url, expected);
}

#[rstest]
#[case::deepseek_plain(
    "deepseek",
    "DEEPSEEK_API_BASE",
    "https://deepseek.example",
    "https://deepseek.example/anthropic/v1/messages"
)]
#[case::deepseek_anthropic(
    "deepseek",
    "DEEPSEEK_ANTHROPIC_API_BASE",
    "https://primary.example",
    "https://primary.example/anthropic/v1/messages"
)]
#[case::tencent_fallback(
    "tencent",
    "TENCENT_API_BASE",
    "https://tencent.example",
    "https://tencent.example/v1/messages"
)]
#[case::minimax(
    "minimax",
    "MINIMAX_API_BASE",
    "https://minimax.example",
    "https://minimax.example/v1/messages"
)]
#[case::edenai(
    "edenai",
    "EDENAI_API_BASE",
    "https://eden.example/v3",
    "https://eden.example/v3/v1/messages"
)]
#[tokio::test]
async fn the_environment_base_feeds_the_url_when_the_caller_names_none(
    #[case] provider: &str,
    #[case] variable: &str,
    #[case] base: &str,
    #[case] expected: &str,
) {
    let fixture = live_fixture(provider, environment_of(&[(variable, base)])).await;
    let config = select_messages_host(provider).unwrap();
    let url = config.complete_url(&fixture.call(), None).unwrap();
    assert_eq!(url, expected);
}

#[rstest]
#[case::deepseek("deepseek", "DEEPSEEK_API_BASE")]
#[case::tencent("tencent", "TENCENT_API_BASE")]
#[case::minimax("minimax", "MINIMAX_API_BASE")]
#[case::edenai("edenai", "EDENAI_API_BASE")]
#[tokio::test]
async fn a_caller_base_wins_over_the_environment_base(
    #[case] provider: &str,
    #[case] variable: &str,
) {
    let fixture = live_fixture(
        provider,
        environment_of(&[(variable, "https://env.example")]),
    )
    .await;
    let config = select_messages_host(provider).unwrap();
    let url = config
        .complete_url(&fixture.call(), Some("https://caller.example"))
        .unwrap();
    assert!(url.starts_with("https://caller.example/"));
}

#[rstest]
#[case::deepseek("deepseek", "DEEPSEEK_ANTHROPIC_API_BASE", "DEEPSEEK_API_BASE")]
#[case::tencent("tencent", "TENCENT_ANTHROPIC_API_BASE", "TENCENT_API_BASE")]
#[tokio::test]
async fn the_specific_base_variable_beats_the_fallback_one(
    #[case] provider: &str,
    #[case] variable: &str,
    #[case] fallback: &str,
) {
    let fixture = live_fixture(
        provider,
        environment_of(&[
            (variable, "https://primary.example"),
            (fallback, "https://fallback.example"),
        ]),
    )
    .await;
    let config = select_messages_host(provider).unwrap();
    let url = config.complete_url(&fixture.call(), None).unwrap();
    assert!(url.starts_with("https://primary.example/"));
}

#[tokio::test]
async fn deepseek_drops_the_custom_tool_type() {
    let mut fixture = fixture(BTreeMap::new());
    fixture.optional_params = custom_tool_request();
    let config = select_messages_host("deepseek").unwrap();
    let mut capabilities = NoCapabilities;
    let body = config
        .transform_request(&mut capabilities, &fixture.call())
        .await
        .unwrap();
    let value = serde_json::to_value(&body).unwrap();
    assert_eq!(value["model"].as_str(), Some("claude-sonnet-4-5"));
    assert_eq!(value["max_tokens"].as_u64(), Some(32));
    assert_eq!(value["messages"][0]["content"].as_str(), Some("hello"));
    assert_eq!(value["tools"][0].get("type"), None);
    assert_eq!(value["tools"][0]["name"].as_str(), Some("run"));
    assert_eq!(
        value["tools"][1]["type"].as_str(),
        Some("web_search_20250305")
    );
}

#[rstest]
#[case::tencent("tencent")]
#[case::minimax("minimax")]
#[tokio::test]
async fn tencent_and_minimax_keep_the_custom_tool_type(#[case] provider: &str) {
    let mut fixture = fixture(BTreeMap::new());
    fixture.optional_params = custom_tool_request();
    let config = select_messages_host(provider).unwrap();
    let mut capabilities = NoCapabilities;
    let body = config
        .transform_request(&mut capabilities, &fixture.call())
        .await
        .unwrap();
    let value = serde_json::to_value(&body).unwrap();
    assert_eq!(value["tools"][0]["type"].as_str(), Some("custom"));
}

#[rstest]
#[case::deepseek("deepseek")]
#[case::tencent("tencent")]
#[case::minimax("minimax")]
#[tokio::test]
async fn the_native_hosts_keep_the_cache_control_ttl(#[case] provider: &str) {
    let mut fixture = fixture(BTreeMap::new());
    fixture.optional_params = cached_system_request();
    let config = select_messages_host(provider).unwrap();
    let mut capabilities = NoCapabilities;
    let body = config
        .transform_request(&mut capabilities, &fixture.call())
        .await
        .unwrap();
    let value = serde_json::to_value(&body).unwrap();
    assert_eq!(
        value["system"][0]["cache_control"]["type"].as_str(),
        Some("ephemeral")
    );
    assert_eq!(
        value["system"][0]["cache_control"]["ttl"].as_str(),
        Some("1h")
    );
}

#[tokio::test]
async fn eden_reduces_the_cache_control_hint_to_its_type() {
    let mut fixture = fixture(BTreeMap::new());
    fixture.optional_params = cached_system_request();
    let config = select_messages_host("edenai").unwrap();
    let mut capabilities = NoCapabilities;
    let body = config
        .transform_request(&mut capabilities, &fixture.call())
        .await
        .unwrap();
    let value = serde_json::to_value(&body).unwrap();
    assert_eq!(
        value["system"][0]["cache_control"]["type"].as_str(),
        Some("ephemeral")
    );
    assert_eq!(value["system"][0]["cache_control"].get("ttl"), None);
    assert_eq!(value["system"][0]["text"].as_str(), Some("be brief"));
}

#[tokio::test]
async fn a_transform_without_max_tokens_is_the_anthropic_error() {
    let mut fixture = fixture(BTreeMap::new());
    fixture.optional_params = Object::new();
    let config = select_messages_host("deepseek").unwrap();
    let mut capabilities = NoCapabilities;
    let error = config
        .transform_request(&mut capabilities, &fixture.call())
        .await
        .unwrap_err();
    assert_eq!(error.status_code(), Some(400));
    assert_eq!(error.class_name(), "AnthropicError");
}

#[rstest]
#[case::deepseek("deepseek")]
#[case::tencent("tencent")]
#[case::minimax("minimax")]
#[case::edenai("edenai")]
fn the_reply_is_returned_as_sent(#[case] provider: &str) {
    let config = select_messages_host(provider).unwrap();
    let mut state = logging_state();
    let record = config
        .transform_response(MessagesHostReply {
            body: REPLY.as_bytes(),
            status: 200,
            limits: &ApiLimits::default(),
            state: &mut state,
        })
        .unwrap();
    let reply = serde_json::to_value(&record).unwrap();
    assert_eq!(reply["id"].as_str(), Some("msg_1"));
    assert_eq!(reply["content"][0]["text"].as_str(), Some("hello"));
    assert_eq!(reply["usage"]["output_tokens"].as_u64(), Some(2));
    let details = serde_json::to_value(&state.model_call_details).unwrap();
    assert!(details["response_cost"].is_null());
}

#[test]
fn eden_logs_the_cost_its_reply_reports() {
    let config = select_messages_host("edenai").unwrap();
    let mut state = logging_state();
    let record = config
        .transform_response(MessagesHostReply {
            body: COSTLY_REPLY.as_bytes(),
            status: 200,
            limits: &ApiLimits::default(),
            state: &mut state,
        })
        .unwrap();
    let reply = serde_json::to_value(&record).unwrap();
    assert_eq!(reply["cost"].as_f64(), Some(0.25_f64));
    let details = serde_json::to_value(&state.model_call_details).unwrap();
    assert_eq!(details["response_cost"].as_f64(), Some(0.25_f64));
}

#[rstest]
#[case::deepseek("deepseek")]
#[case::tencent("tencent")]
#[case::minimax("minimax")]
fn the_native_hosts_never_log_a_response_cost(#[case] provider: &str) {
    let config = select_messages_host(provider).unwrap();
    let mut state = logging_state();
    let record = config
        .transform_response(MessagesHostReply {
            body: COSTLY_REPLY.as_bytes(),
            status: 200,
            limits: &ApiLimits::default(),
            state: &mut state,
        })
        .unwrap();
    let reply = serde_json::to_value(&record).unwrap();
    assert_eq!(reply["cost"].as_f64(), Some(0.25_f64));
    let details = serde_json::to_value(&state.model_call_details).unwrap();
    assert!(details["response_cost"].is_null());
}

#[rstest]
#[case::not_json("<html>bad gateway</html>", 502, 502)]
#[case::not_an_object("[]", 200, 500)]
fn a_reply_the_parent_cannot_read_is_the_anthropic_error(
    #[case] body: &str,
    #[case] status: u16,
    #[case] expected: u16,
) {
    let config = select_messages_host("deepseek").unwrap();
    let mut state = logging_state();
    let error = config
        .transform_response(MessagesHostReply {
            body: body.as_bytes(),
            status,
            limits: &ApiLimits::default(),
            state: &mut state,
        })
        .unwrap_err();
    assert_eq!(error.status_code(), Some(expected));
    assert_eq!(error.class_name(), "AnthropicError");
}

#[rstest]
#[case::deepseek("deepseek", "BaseLLMException")]
#[case::tencent("tencent", "BaseLLMException")]
#[case::minimax("minimax", "BaseLLMException")]
#[case::edenai("edenai", "EdenAIException")]
fn error_class_returns_the_providers_exception_class(#[case] provider: &str, #[case] class: &str) {
    let config = select_messages_host(provider).unwrap();
    let exception = config.error_class("upstream failed", 529);
    assert_eq!(exception.class_name, class);
    assert_eq!(exception.status_code, 529);
    assert_eq!(exception.message, "upstream failed");
}
