#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::sections::proxy_custom_dispatch::Settings as DispatchSettings;
use betterlite_config::sections::proxy_provider_options::Settings as ProxyOptions;
use betterlite_config::types::{LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::chat::ChatRequest;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use http::header::{AUTHORIZATION, CONTENT_TYPE};
use rstest::rstest;
use secrecy::SecretString;
use tracing::field::{Field, Visit};
use tracing::subscriber::with_default;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::layer::{Context, Layer};
use url::Url;

use super::{LegacyInputs, LegacySettings};
use crate::aiohttp_openai_dispatch::AiohttpOpenAi;
use crate::legacy_dispatch::{aleph, custom, proxy};
use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedRequest};
use crate::provider::Adapter as _;

// what ChatDeployment::resolve_with fills an absent base with
const OPENAI_BASE: &str = "https://api.openai.com/v1";
const CUSTOM_BASE: &str = "http://10.0.0.1:8080/generate";
const GLOBAL_ALEPH_BASE: &str = "https://global.example/complete";
const HI: &[u8] = br#"{"messages":[{"role":"user","content":"hi"}]}"#;

fn deployment(api_base: &str, legacy: LegacyInputs) -> Deployment {
    Deployment {
        model: String::from("legacy-model"),
        api_base: String::from(api_base),
        endpoint: Url::parse(api_base).unwrap(),
        api_key: Some(SecretString::from(String::from("own-key"))),
        authorization: None,
        organization: None,
        timeout: Duration::from_secs(30),
        max_retries: None,
        drop_params: None,
        additional_drop_params: Vec::new(),
        global_drop_params: false,
        openai_system_messages_first: false,
        provider_affinity_header: None,
        anthropic: None,
        regional: None,
        self_hosted: None,
        subscription: None,
        model_id: None,
        legacy: Some(legacy),
        aws_environment: None,
    }
}

// ALEPH_ALPHA_API_BASE is always set; ALEPH_ALPHA_API_KEY, litellm.api_base and litellm.api_key vary per case
fn settings(
    environment_key: Option<&str>,
    global_base: Option<&str>,
    global_key: Option<&str>,
) -> LegacySettings {
    LegacySettings {
        dispatch: DispatchSettings {
            aleph_alpha_key: None,
            aleph_alpha_api_key: environment_key.map(|key| SecretString::from(key.to_owned())),
            alephalpha_api_key: None,
            aleph_alpha_api_base: Some(String::from("https://aleph.example/complete")),
            custom_provider_map: Vec::new(),
        },
        proxy: ProxyOptions::default(),
        api_base: global_base.map(str::to_owned),
        api_key: global_key.map(|key| SecretString::from(key.to_owned())),
        openai_key: None,
        headers: BTreeMap::from([(String::from("x-global"), String::from("one"))]),
        http2: false,
    }
}

fn inputs(values: LegacySettings, configured: bool) -> LegacyInputs {
    LegacyInputs {
        settings: Arc::new(values),
        base_configured: configured,
        key_configured: configured,
    }
}

fn chat(body: &[u8]) -> OperationRequest {
    OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from("client-alias"),
        request: ChatRequest::parse(body).unwrap(),
        control: ControlOptions::default(),
    }))
}

#[rstest]
#[case::past_the_openai_fallbacks(
    settings(Some("env-key"), None, None),
    OPENAI_BASE,
    false,
    "https://aleph.example/complete",
    "Bearer env-key"
)]
#[case::litellm_base_first_and_key_last(
    settings(None, Some(GLOBAL_ALEPH_BASE), Some("global-key")),
    OPENAI_BASE,
    false,
    GLOBAL_ALEPH_BASE,
    "Bearer global-key"
)]
#[case::the_deployments_own_values(
    settings(Some("env-key"), Some(GLOBAL_ALEPH_BASE), Some("global-key")),
    "https://own.example/complete",
    true,
    "https://own.example/complete",
    "Bearer own-key"
)]
fn seam_aleph_takes_main_py_chains(
    #[case] legacy: LegacySettings,
    #[case] api_base: &str,
    #[case] configured: bool,
    #[case] url: &str,
    #[case] bearer: &str,
) {
    let deployment = deployment(api_base, inputs(legacy, configured));
    let call = aleph::prepare(&chat(HI), &deployment).unwrap();
    assert_eq!(call.request.url.as_str(), url);
    let authorization = call.request.headers.get(AUTHORIZATION).unwrap();
    assert_eq!(authorization.to_str().unwrap(), bearer);
}

#[rstest]
#[case::litellm_api_base_first(
    Some("http://global.example/generate"),
    "http://global.example/generate"
)]
#[case::the_deployments_own_base(None, CUSTOM_BASE)]
fn seam_custom_puts_litellm_api_base_first(#[case] global: Option<&str>, #[case] url: &str) {
    let deployment = deployment(CUSTOM_BASE, inputs(settings(None, global, None), true));
    let call = custom::prepare(&chat(HI), &deployment).unwrap();
    assert_eq!(call.url.as_str(), url);
}

#[test]
fn seam_custom_without_any_base_fails_with_litellms_value_error() {
    let deployment = deployment(OPENAI_BASE, inputs(settings(None, None, None), false));
    let refused = custom::prepare(&chat(HI), &deployment).unwrap_err();
    let OperationError::Decode { source, .. } = refused else {
        panic!("a custom deployment without a base fails before any request");
    };
    assert_eq!(
        source.to_string(),
        "api_base not set. Set api_base or litellm.api_base for custom endpoints"
    );
}

// a litellm_proxy/gpt-4o deployment with no base or key of its own, resolved over the given environment
fn proxy_deployment(environment: &BTreeMap<String, String>) -> ChatDeployment {
    let catalog = ModelCatalog::default();
    let names = BTreeSet::new();
    let context = ResolutionContext {
        catalog: &catalog,
        known_model_names: &names,
        custom_providers: &names,
        environment,
        registry: JSONProviderRegistry::default(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let listed = ModelDeployment {
        model_name: String::from("proxied"),
        litellm_params: LiteLlmParams {
            ssl_verify: None,
            model: Some(String::from("litellm_proxy/gpt-4o")),
            api_base: None,
            api_key: None,
            api_version: None,
            timeout: None,
            stream_timeout: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo::default(),
    };
    ChatDeployment::resolve_with(&listed, &OpenAiDefaults::default(), None, &context).unwrap()
}

// get_llm_provider fills a litellm_proxy deployment's absent base and key from LITELLM_PROXY_API_BASE and LITELLM_PROXY_API_KEY
#[test]
fn seam_litellm_proxy_without_its_own_values_takes_the_proxy_variables() {
    let environment = BTreeMap::from([
        (
            String::from("LITELLM_PROXY_API_BASE"),
            String::from("http://proxy.example:4000"),
        ),
        (
            String::from("LITELLM_PROXY_API_KEY"),
            String::from("proxy-key"),
        ),
    ]);
    let mut deployment = Deployment::from_chat(&proxy_deployment(&environment));
    deployment.legacy = Some(inputs(settings(None, None, None), false));
    let capabilities = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    let call = proxy::prepare(&chat(HI), &deployment, &capabilities).unwrap();
    assert_eq!(call.url.host_str(), Some("proxy.example"));
    assert_eq!(call.url.port(), Some(4000));
    let authorization = call.headers.get(AUTHORIZATION).unwrap();
    assert_eq!(authorization.to_str().unwrap(), "Bearer proxy-key");
}

fn aiohttp_call(body: &[u8], legacy: Option<LegacyInputs>) -> PreparedChat {
    let mut deployment = deployment(
        "http://127.0.0.1:1/chat/completions",
        inputs(settings(None, None, None), true),
    );
    deployment.legacy = legacy;
    let capabilities = CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    };
    let prepared = AiohttpOpenAi
        .prepare(&chat(body), &deployment, &capabilities)
        .unwrap();
    let PreparedRequest::Chat(call) = prepared else {
        panic!("a buffered aiohttp call is a chat request");
    };
    *call
}

// AiohttpOpenAIChatConfig.validate_environment answers only Authorization, so litellm.headers never reaches the wire
#[test]
fn seam_aiohttp_sends_only_its_bearer_whatever_litellm_headers_hold() {
    let call = aiohttp_call(HI, Some(inputs(settings(None, None, None), true)));
    let headers = &call.http.headers;
    assert_eq!(headers.len(), 2);
    assert_eq!(headers.get(AUTHORIZATION).unwrap(), "Bearer own-key");
    assert_eq!(headers.get(CONTENT_TYPE).unwrap(), "application/json");
    assert!(headers.get("x-global").is_none());
}

// main.py puts a non-None extra_headers in optional_params, and the transformation spreads those into the body
#[rstest]
#[case::with_the_seam(
    br#"{"messages":[{"role":"user","content":"hi"}],"extra_headers":{"x-extra":"two"}}"#,
    true,
    true
)]
#[case::a_null_value(
    br#"{"messages":[{"role":"user","content":"hi"}],"extra_headers":null}"#,
    true,
    false
)]
#[case::without_the_seam(
    br#"{"messages":[{"role":"user","content":"hi"}],"extra_headers":{"x-extra":"two"}}"#,
    false,
    false
)]
fn seam_aiohttp_sends_extra_headers_in_the_body(
    #[case] body: &[u8],
    #[case] seam: bool,
    #[case] sent: bool,
) {
    let legacy = seam.then(|| inputs(settings(None, None, None), true));
    let call = aiohttp_call(body, legacy);
    let JsonValue::Object(fields) = serde_json::from_slice::<JsonValue>(&call.http.body).unwrap()
    else {
        panic!("the aiohttp body is an object");
    };
    assert_eq!(fields.contains_key("extra_headers"), sent);
    assert!(call.http.headers.get("x-extra").is_none());
}

// the message of every WARN event a run logs
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

#[derive(Default)]
struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            self.0 = format!("{value:?}");
        }
    }
}

impl<S: Subscriber> Layer<S> for Warnings {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        if event.metadata().level() == &Level::WARN {
            let mut message = Message::default();
            event.record(&mut message);
            self.0.lock().unwrap().push(message.0);
        }
    }
}

#[rstest]
#[case::http2_on(true, 1_usize)]
#[case::http2_off(false, 0_usize)]
fn seam_aiohttp_warns_under_http2_on_each_request(#[case] http2: bool, #[case] expected: usize) {
    let mut values = settings(None, None, None);
    values.http2 = http2;
    let legacy = inputs(values, true);
    let warnings = Warnings::default();
    let subscriber = tracing_subscriber::registry().with(warnings.clone());
    with_default(subscriber, || aiohttp_call(HI, Some(legacy)));
    let logged = warnings.0.lock().unwrap().clone();
    assert_eq!(logged.len(), expected);
    for text in logged {
        assert_eq!(
            text,
            "litellm.http2 is enabled but aiohttp_openai/ always uses aiohttp, which has no HTTP/2 client; this request stays on HTTP/1.1"
        );
    }
}
