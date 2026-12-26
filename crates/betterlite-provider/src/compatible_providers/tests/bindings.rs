#![cfg(test)]

use super::super::{Compatible, CompatiblePrepared, compatible_prepared};
use crate::operation::{ChatOperation, OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedRequest};
use crate::provider::Adapter as _;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::ModelCatalog;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

pub(super) fn deployment(source: &str, environment: &[(&str, &str)], params: &str) -> Deployment {
    let lookup = environment
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect::<BTreeMap<_, _>>();
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(source)
    .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let secrets = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(lookup)),
    };
    let runtime =
        RegionalRuntime::new(&config, &client, Arc::new(ModelCatalog::default()), secrets).unwrap();
    let mut resolved = Deployment::from_params(serde_json::from_str(params).unwrap()).unwrap();
    resolved.regional = Some(Arc::new(runtime));
    resolved
}

// the host's adapter and its chat operation, built outside the Result helper below
fn chat_call(slug: &str, deployment: &Deployment, body: &str) -> (Compatible, OperationRequest) {
    let request = serde_json::from_str(body).unwrap();
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: deployment.model.clone(),
        request,
        control: ControlOptions::default(),
    }));
    (Compatible::from_slug(slug).unwrap(), operation)
}

pub(super) fn prepared(
    slug: &str,
    deployment: &Deployment,
    body: &str,
) -> Result<PreparedRequest, OperationError> {
    let (adapter, operation) = chat_call(slug, deployment, body);
    adapter.prepare(
        &operation,
        deployment,
        &CatalogCapabilities {
            chat_models: BTreeSet::new(),
            text_models: BTreeSet::new(),
        },
    )
}

pub(super) fn prepare(slug: &str, deployment: &Deployment, body: &str) -> PreparedChat {
    let PreparedRequest::Compatible(binding) = prepared(slug, deployment, body).unwrap() else {
        panic!("compatible request")
    };
    let PreparedRequest::Chat(chat) = *binding.inner else {
        panic!("chat request")
    };
    *chat
}

#[rstest]
#[case::generic("empower", "/v1/chat/completions", "gpt-4o")]
#[case::json("publicai", "/v1/chat/completions", "gpt-4o")]
#[case::gradient("gradient_ai", "/v1/api/v1/chat/completions", "gpt-4o")]
#[case::heroku("heroku", "/v1/v1/chat/completions", "gpt-4o")]
#[case::cometapi("cometapi", "/v1/chat/completions", "gpt-4o")]
#[case::datarobot("datarobot", "/v1/", "gpt-4o")]
#[case::clarifai("clarifai", "/v1/chat/completions", "user.app.model")]
#[case::deepinfra("deepinfra", "/v1/chat/completions", "gpt-4o")]
#[case::deepseek("deepseek", "/v1/chat/completions", "gpt-4o")]
#[case::featherless("featherless_ai", "/v1/chat/completions", "gpt-4o")]
#[case::aiml("aiml", "/v1/chat/completions", "gpt-4o")]
#[case::baseten("baseten", "/v1/chat/completions", "gpt-4o")]
#[case::cerebras("cerebras", "/v1/chat/completions", "gpt-4o")]
#[case::inception("inception", "/v1/chat/completions", "gpt-4o")]
#[case::hyperbolic("hyperbolic", "/v1/chat/completions", "gpt-4o")]
#[case::lambda("lambda_ai", "/v1/chat/completions", "gpt-4o")]
#[tokio::test]
async fn host_binding_preserves_endpoint_headers_and_body(
    #[case] slug: &str,
    #[case] path: &str,
    #[case] model: &str,
) {
    let params = format!(
        r#"{{"model":"{model}","api_base":"https://mock.test/v1","api_key":"fixture-secret"}}"#
    );
    let selected = deployment("", &[], &params);
    let prepared = prepare(
        slug,
        &selected,
        r#"{"model":"alias","messages":[{"role":"user","content":"hello"}],"temperature":0.2}"#,
    );
    assert_eq!(prepared.http.url.path(), path);
    // the deployment's own base wins over the provider default the identity would otherwise resolve
    assert_eq!(prepared.http.url.host_str(), Some("mock.test"));
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer fixture-secret"
    );
    assert!(!format!("{prepared:?}").contains("fixture-secret"));
    assert_eq!(prepared.client_model.as_deref(), Some("alias"));
    let body: Object = serde_json::from_slice(&prepared.http.body).unwrap();
    assert_eq!(
        body.get("temperature"),
        Some(&serde_json::from_str::<Json>("0.2").unwrap())
    );
    assert!(body.contains_key("messages"));
}

#[tokio::test]
async fn gdc_binding_uses_project_settings_and_replaces_quota_header() {
    let settings = "model_list:\n- model_name: alias\n  litellm_params:\n    model: gdc/gemini\n    vertex_project: tenant\n    vertex_location: region\n";
    let selected = deployment(
        settings,
        &[],
        r#"{"model":"gemini","api_base":"https://mock.test","api_key":"fixture-secret"}"#,
    );
    let prepared = prepare(
        "gdc",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"extra_headers":{"X-Goog-User-Project":"wrong"}}"#,
    );
    assert_eq!(
        prepared.http.url.path(),
        "/v1/projects/tenant/locations/region/chat/completions"
    );
    assert_eq!(
        prepared.http.headers.get("x-goog-user-project").unwrap(),
        "projects/tenant"
    );
    assert!(!format!("{prepared:?}").contains("fixture-secret"));
    let body: Object = serde_json::from_slice(&prepared.http.body).unwrap();
    assert_eq!(body.get("model"), Some(&Json::Text(String::from("gemini"))));
    assert!(!body.contains_key("vertex_project"));
}

#[tokio::test]
async fn gradient_binding_prefers_global_base() {
    let selected = deployment(
        "litellm_settings:\n  api_base: https://global.test\n",
        &[("GRADIENT_AI_AGENT_ENDPOINT", "https://agent.test")],
        r#"{"model":"fixture","api_base":"https://context.test","api_key":"fixture-key"}"#,
    );
    let prepared = prepare(
        "gradient_ai",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://global.test/api/v1/chat/completions"
    );
}

// the router attempt answers the provider's variables and hands prepare the deployment with them
#[rstest]
#[case::deepseek("deepseek", "DEEPSEEK_API_KEY", "DEEPSEEK_API_BASE")]
#[case::featherless("featherless_ai", "FEATHERLESS_AI_API_KEY", "FEATHERLESS_AI_API_BASE")]
#[case::publicai("publicai", "PUBLICAI_API_KEY", "PUBLICAI_API_BASE")]
#[case::cerebras("cerebras", "CEREBRAS_API_KEY", "CEREBRAS_API_BASE")]
#[case::friendliai("friendliai", "FRIENDLIAI_API_KEY", "FRIENDLI_API_BASE")]
#[case::galadriel("galadriel", "GALADRIEL_API_KEY", "GALADRIEL_API_BASE")]
#[case::aiml("aiml", "AIML_API_KEY", "AIML_API_BASE")]
#[tokio::test]
async fn host_binding_resolves_environment(
    #[case] slug: &str,
    #[case] key: &str,
    #[case] base: &str,
) {
    let selected = chat_deployment(
        slug,
        &[(key, "env-secret"), (base, "https://environment.test")],
        None,
    );
    let prepared = prepare(
        slug,
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
    );
    assert_eq!(prepared.http.url.host_str(), Some("environment.test"));
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer env-secret"
    );
}

#[tokio::test]
async fn prepared_binding_rejects_wrong_provider_and_unwrapped_requests() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"fixture","api_base":"https://mock.test","api_key":"fixture-key"}"#,
    );
    let chat = prepare(
        "empower",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
    );
    let plain = PreparedRequest::Chat(Box::new(chat));
    assert!(matches!(
        compatible_prepared(&plain, ProviderId::Publicai),
        Err(OperationError::UnsupportedOperation { .. })
    ));
    let wrapped = PreparedRequest::Compatible(CompatiblePrepared {
        provider: ProviderId::Empower,
        inner: Box::new(plain),
    });
    assert!(matches!(
        compatible_prepared(&wrapped, ProviderId::Publicai),
        Err(OperationError::UnsupportedOperation { .. })
    ));
    assert!(matches!(
        compatible_prepared(&wrapped, ProviderId::Empower).unwrap(),
        PreparedRequest::Chat(_)
    ));
}

#[tokio::test]
async fn global_drop_reaches_deepinfra_tool_choice_policy() {
    let mut selected = deployment(
        "",
        &[],
        r#"{"model":"fixture","api_base":"https://mock.test","api_key":"fixture-key"}"#,
    );
    selected.global_drop_params = true;
    let prepared = prepare(
        "deepinfra",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"tool_choice":"required"}"#,
    );
    let body: Object = serde_json::from_slice(&prepared.http.body).unwrap();
    assert!(!body.contains_key("tool_choice"));
}

#[rstest]
#[case::generic("empower")]
#[case::featherless("featherless_ai")]
#[tokio::test]
async fn host_authorization_override_policy(#[case] slug: &str) {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"fixture","api_base":"https://mock.test","api_key":"fixture-key"}"#,
    );
    let prepared = prepare(
        slug,
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"extra_headers":{"Authorization":"Bearer caller"}}"#,
    );
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer caller"
    );
}

#[test]
fn empower_redacts_each_caller_credential_header() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"fixture","api_base":"https://mock.test","api_key":"fixture-key"}"#,
    );
    let prepared = prepare(
        "empower",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"extra_headers":{"x-api-key":"empower-sentinel","aUtHoRiZaTiOn":"Bearer mixed-sentinel"}}"#,
    );
    assert_eq!(
        prepared.http.headers.get("x-api-key").unwrap(),
        "empower-sentinel"
    );
    let authorization = prepared.http.headers.get("authorization").unwrap();
    assert!(authorization.is_sensitive());
    let printed = format!("{prepared:?}");
    assert!(!printed.contains("empower-sentinel"), "{printed}");
    assert!(!printed.contains("mixed-sentinel"), "{printed}");
}

#[rstest]
#[case::cometapi("cometapi", true)]
#[case::compactifai("compactifai", true)]
#[case::datarobot("datarobot", true)]
#[case::deepseek("deepseek", true)]
#[case::gradient("gradient_ai", true)]
#[case::heroku("heroku", true)]
#[case::aiml("aiml", false)]
#[case::helicone("helicone", false)]
#[case::empower("empower", false)]
#[tokio::test]
async fn a_buffered_chat_carries_the_stream_flag_its_provider_config_maps(
    #[case] slug: &str,
    #[case] carried: bool,
) {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"gpt-4o","api_base":"https://mock.test/v1","api_key":"fixture-secret"}"#,
    );
    let prepared = prepare(
        slug,
        &selected,
        r#"{"messages":[{"role":"user","content":"hello"}]}"#,
    );
    let body: Object = serde_json::from_slice(&prepared.http.body).unwrap();
    if carried {
        assert_eq!(body.get("stream"), Some(&Json::Bool(false)));
    } else {
        assert!(!body.contains_key("stream"));
    }
}

#[rstest]
#[case::registry_fallback("veniceai", "max_tokens")]
#[case::registry_mapping("publicai", "max_tokens")]
#[case::registry_keep("helicone", "max_completion_tokens")]
#[case::registry_keep_second("parasail", "max_completion_tokens")]
#[case::generic_host("aiml", "max_tokens")]
#[case::datarobot("datarobot", "max_tokens")]
#[tokio::test]
async fn the_token_limit_param_follows_the_provider_parameter_config(
    #[case] slug: &str,
    #[case] expected: &str,
) {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"gpt-4o","api_base":"https://mock.test/v1","api_key":"fixture-secret"}"#,
    );
    let prepared = prepare(
        slug,
        &selected,
        r#"{"messages":[{"role":"user","content":"hello"}],"max_completion_tokens":16}"#,
    );
    let body: Object = serde_json::from_slice(&prepared.http.body).unwrap();
    let limit: Json = serde_json::from_str("16").unwrap();
    assert_eq!(body.get(expected), Some(&limit));
    let other = if expected == "max_tokens" {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    assert!(!body.contains_key(other));
}

#[tokio::test]
async fn openai_like_chat_is_refused_as_an_unknown_provider() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"fixture","api_base":"https://mock.test","api_key":"fixture-key"}"#,
    );
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: selected.model.clone(),
        request: serde_json::from_str(r#"{"messages":[{"role":"user","content":"hi"}]}"#).unwrap(),
        control: ControlOptions::default(),
    }));
    let error = Compatible::from_slug("openai_like")
        .unwrap()
        .prepare(
            &operation,
            &selected,
            &CatalogCapabilities {
                chat_models: BTreeSet::new(),
                text_models: BTreeSet::new(),
            },
        )
        .unwrap_err();
    assert!(matches!(
        error,
        OperationError::UnknownProvider { provider } if provider == "openai_like"
    ));
}

#[tokio::test]
async fn gdc_transform_strips_provider_prefix() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"gdc/gemini","api_base":"https://mock.test/v1/projects/tenant/locations/region/chat/completions","api_key":"fixture-key"}"#,
    );
    let prepared = prepare(
        "gdc",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
    );
    let body: Object = serde_json::from_slice(&prepared.http.body).unwrap();
    assert_eq!(body.get("model"), Some(&Json::Text(String::from("gemini"))));
}

#[tokio::test]
async fn heroku_transform_collapses_text_parts() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"fixture","api_base":"https://mock.test","api_key":"fixture-key"}"#,
    );
    let prepared = prepare(
        "heroku",
        &selected,
        r#"{"messages":[{"role":"user","content":[{"type":"text","text":"hi"}]}]}"#,
    );
    let body: Object = serde_json::from_slice(&prepared.http.body).unwrap();
    let Json::List(messages) = body.get("messages").unwrap() else {
        panic!("messages")
    };
    let Json::Object(message) = messages.first().unwrap() else {
        panic!("message")
    };
    assert_eq!(
        message.get("content"),
        Some(&Json::Text(String::from("hi")))
    );
}

fn chat_deployment(slug: &str, environment: &[(&str, &str)], api_key: Option<&str>) -> Deployment {
    let credential = api_key
        .map(|key| format!("    api_key: {key}\n"))
        .unwrap_or_default();
    let source = format!(
        "model_list:\n- model_name: alias\n  litellm_params:\n    model: {slug}/org/model\n{credential}"
    );
    let lookup = environment
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect::<BTreeMap<_, _>>();
    let config = ConfigLoader {
        lookup: lookup.clone(),
    }
    .load(&source)
    .unwrap();
    let catalog = ModelCatalog::default();
    let names = BTreeSet::new();
    let context = ResolutionContext {
        catalog: &catalog,
        known_model_names: &names,
        custom_providers: &names,
        environment: &lookup,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let chat = ChatDeployment::resolve_with(
        config.model_list.first().unwrap(),
        &OpenAiDefaults::default(),
        None,
        &context,
    )
    .unwrap();
    let mut selected = Deployment::from_chat(&chat);
    selected.regional = deployment("", environment, r#"{"model":"fixture"}"#).regional;
    selected
}

#[rstest]
#[case::bytez(
    "bytez",
    "",
    "https://api.bytez.com/models/v2/org/model",
    "Key fixture-secret"
)]
#[case::empower(
    "empower",
    "https://environment.test/v1",
    "https://environment.test/v1/chat/completions",
    "Bearer fixture-secret"
)]
#[tokio::test]
async fn chat_deployments_without_bases_reach_provider_urls(
    #[case] slug: &str,
    #[case] base: &str,
    #[case] url: &str,
    #[case] authorization: &str,
) {
    let selected = chat_deployment(
        slug,
        &[("EMPOWER_API_BASE", "https://environment.test/v1")],
        Some("fixture-secret"),
    );
    assert_eq!(selected.api_base, base);
    let prepared = prepare(
        slug,
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
    );
    assert_eq!(prepared.http.url.as_str(), url);
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        authorization
    );
}

#[tokio::test]
async fn generic_chat_without_a_base_rejects_the_placeholder_endpoint() {
    use super::super::{error::BindingError, execution, wire};
    use betterlite_config::sections::compatible_provider_settings::Settings;
    let selected = chat_deployment("openai_like", &[], Some("fixture-secret"));
    let compatible = Compatible::from_slug("openai_like").unwrap();
    let effective = execution::effective_deployment(compatible, &selected).unwrap();
    assert_eq!(effective.endpoint, selected.endpoint);
    assert!(effective.api_base.is_empty());
    assert!(matches!(
        wire::endpoint(
            compatible.provider,
            &effective,
            &Settings::default(),
            &Object::new(),
            None
        ),
        Err(BindingError::MissingApiBase {
            provider: ProviderId::OpenaiLike
        })
    ));
}

#[tokio::test]
async fn gradient_missing_key_is_refused_before_transport() {
    let mut selected = chat_deployment("gradient_ai", &[], Some("fixture-secret"));
    selected.api_key = None;
    let result = prepared(
        "gradient_ai",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
    );
    assert!(matches!(result, Err(OperationError::MissingApiKey)));
}

#[test]
fn compatible_chat_sends_the_supplied_headers() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"gpt-4o","api_base":"https://mock.test/v1","api_key":"fixture-key"}"#,
    );
    let prepared = prepare(
        "empower",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"headers":{"x-body":"one","x-shared":"body"},"extra_headers":{"x-shared":"extra","x-extra":"two"}}"#,
    );
    assert_eq!(prepared.http.headers.get("x-body").unwrap(), "one");
    assert_eq!(prepared.http.headers.get("x-shared").unwrap(), "extra");
    assert_eq!(prepared.http.headers.get("x-extra").unwrap(), "two");
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer fixture-key"
    );
    let body: Object = serde_json::from_slice(&prepared.http.body).unwrap();
    assert!(!body.contains_key("headers"));
    assert!(!body.contains_key("extra_headers"));
}
