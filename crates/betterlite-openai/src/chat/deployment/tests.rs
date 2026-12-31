#![cfg(test)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::ModelDeployment;
use betterlite_models::catalog::{BundledCatalog, ModelCatalog};
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::environment::EnvironmentLookup;
use betterlite_models::provider_defaults_a::policies::{ModelSets, ProviderPolicies};
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;

use super::request_params::merged_request;
use super::{ChatDeployment, DeploymentError, OpenAiDefaults, Provider};
use crate::chat::ChatRequest;

fn deployment(entry: &str) -> ModelDeployment {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load(&format!("model_list:\n  - {entry}\n")).unwrap();
    config.model_list.into_iter().next().unwrap()
}

fn defaults() -> OpenAiDefaults {
    OpenAiDefaults {
        request_timeout: Some(45.5),
        api_bases: vec![String::new(), "http://settings/v2/".to_owned()],
        api_keys: vec![SecretString::from("settings-key")],
        organization: Some("org-1".to_owned()),
        global_drop_params: false,
    }
}

#[test]
fn carries_the_proxy_wide_drop_params() {
    let entry = "{model_name: g, litellm_params: {model: openai/m}}";
    let mut defaults = defaults();
    defaults.global_drop_params = true;
    let resolved = ChatDeployment::resolve(&deployment(entry), &defaults).unwrap();
    assert!(resolved.global_drop_params);
    let plain = ChatDeployment::resolve(&deployment(entry), &OpenAiDefaults::default()).unwrap();
    assert!(!plain.global_drop_params);
}

#[test]
fn resolves_the_deployment_as_configured() {
    let entry = "{model_name: g, litellm_params: {model: openai/m, api_base: 'http://h/v1?x=1', api_key: k, timeout: 2.5, rpm: 10}}";
    let resolved = ChatDeployment::resolve(&deployment(entry), &defaults()).unwrap();
    assert_eq!(resolved.model_group, "g");
    assert_eq!(resolved.litellm_model, "openai/m");
    assert_eq!(
        resolved.provider,
        Provider::OpenAi {
            model: "m".to_owned()
        }
    );
    assert_eq!(resolved.api_base, "http://h/v1");
    assert_eq!(
        resolved.endpoint.as_str(),
        "http://h/v1/chat/completions?x=1"
    );
    assert_eq!(resolved.api_key.unwrap().expose_secret(), "k");
    assert_eq!(resolved.organization.as_deref(), Some("org-1"));
    assert_eq!(resolved.timeout, Duration::from_millis(2500));
    assert_eq!(resolved.timeout_seconds.to_string(), "2.5");
}

#[test]
fn falls_back_to_settings_then_to_litellm_defaults() {
    let entry = "{model_name: g, litellm_params: {model: openai/m}}";
    let resolved = ChatDeployment::resolve(&deployment(entry), &defaults()).unwrap();
    assert_eq!(
        resolved.endpoint.as_str(),
        "http://settings/v2/chat/completions"
    );
    assert_eq!(resolved.api_key.unwrap().expose_secret(), "settings-key");
    assert_eq!(resolved.timeout_seconds.to_string(), "45.5");
    let bare = ChatDeployment::resolve(&deployment(entry), &OpenAiDefaults::default()).unwrap();
    assert_eq!(
        bare.endpoint.as_str(),
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(bare.api_base, "https://api.openai.com/v1");
    assert!(bare.api_key.is_none());
    assert_eq!(bare.timeout, Duration::from_mins(100));
}

#[test]
fn keeps_other_providers_for_a_clear_refusal() {
    let entry = "{model_name: g, litellm_params: {model: azure/m}}";
    let resolved = ChatDeployment::resolve(&deployment(entry), &defaults()).unwrap();
    assert_eq!(
        resolved.provider,
        Provider::Unsupported {
            model: "azure/m".to_owned()
        }
    );
}

#[rstest]
#[case::bad_api_base("{model_name: g, litellm_params: {model: openai/m, api_base: 'not a url'}}")]
#[case::negative_timeout("{model_name: g, litellm_params: {model: openai/m, timeout: -1}}")]
fn refuses_deployments_that_cannot_be_called(#[case] entry: &str) {
    let error = ChatDeployment::resolve(&deployment(entry), &defaults()).unwrap_err();
    assert!(matches!(
        error,
        DeploymentError::ApiBase { .. } | DeploymentError::Timeout { .. }
    ));
    assert!(error.to_string().contains("model_list entry g"));
}

#[rstest]
#[case::an_unknown_model("{model_name: g, litellm_params: {model: not-a-known-model}}")]
#[case::a_missing_model("{model_name: g, litellm_params: {}}")]
fn a_model_no_provider_places_is_a_resolution_error(#[case] entry: &str) {
    let error = ChatDeployment::resolve(&deployment(entry), &defaults()).unwrap_err();
    assert!(matches!(error, DeploymentError::Resolution { .. }));
    assert!(error.to_string().contains("LLM Provider NOT provided"));
}

#[rstest]
#[case::litellm_oracle_hash(
    "{model_name: oracle-model, litellm_params: {model: openai/oracle-model, api_base: 'http://127.0.0.1:40985', api_key: oracle-key}}",
    "ad74a715c2e662440c2597e7713f81cb31cbcdb7d139bfa2ca9bd42dd0ca28c7"
)]
#[case::numbers_join_the_hash(
    "{model_name: g, litellm_params: {model: openai/m, api_base: 'http://h/v1', timeout: 2.5, rpm: 10}}",
    "efa3c14c049d9858bed00cb57bca6596797e7ae2651990121c79a959f20309c0"
)]
#[case::configured_id_wins(
    "{model_name: g, litellm_params: {model: openai/m}, model_info: {id: fixed-id}}",
    "fixed-id"
)]
fn derives_the_model_id_like_litellm(#[case] entry: &str, #[case] id: &str) {
    let resolved = ChatDeployment::resolve(&deployment(entry), &OpenAiDefaults::default()).unwrap();
    assert_eq!(resolved.model_id, id);
}

#[rstest]
#[case::userinfo_leaves_the_stored_base(
    "http://other:pass@h/v2",
    "http://h/v2|http://h/v2/chat/completions|Basic b3RoZXI6cGFzcw=="
)]
#[case::a_plain_base_clears_the_basic_header(
    "http://h/v2",
    "http://h/v2|http://h/v2/chat/completions|-"
)]
fn override_base_replaces_the_url_and_the_credential(#[case] base: &str, #[case] expected: &str) {
    let entry = "{model_name: g, litellm_params: {model: openai/m, api_base: 'http://user:pass@first/v1', api_key: k}}";
    let mut resolved = ChatDeployment::resolve(&deployment(entry), &defaults()).unwrap();
    resolved.override_base(base).unwrap();
    let observed = format!(
        "{}|{}|{}",
        resolved.api_base,
        resolved.endpoint,
        resolved
            .authorization
            .as_ref()
            .map_or("-", |header| header.expose_secret()),
    );
    assert_eq!(observed, expected);
}

#[test]
fn override_base_refuses_another_scheme_by_key() {
    let entry =
        "{model_name: g, litellm_params: {model: openai/m, api_base: 'http://h/v1', api_key: k}}";
    let mut resolved = ChatDeployment::resolve(&deployment(entry), &defaults()).unwrap();
    let error = resolved.override_base("ftp://h/v2").unwrap_err();
    assert!(
        error.to_string().contains("litellm_params.api_base"),
        "{error}"
    );
}

#[rstest]
#[case::basic_beats_the_api_key("http://user:pass@h/v1", Some("k"), Some("Basic dXNlcjpwYXNz"))]
#[case::basic_needs_no_api_key("http://user:pass@h/v1", None, Some("Basic dXNlcjpwYXNz"))]
#[case::the_api_key_becomes_the_bearer("http://h/v1", Some("k"), Some("Bearer k"))]
#[case::no_credential_is_absent("http://h/v1", None, None)]
fn credential_prefers_userinfo_over_the_api_key(
    #[case] api_base: &str,
    #[case] api_key: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let entry =
        format!("{{model_name: g, litellm_params: {{model: openai/m, api_base: '{api_base}'}}}}");
    let mut resolved =
        ChatDeployment::resolve(&deployment(&entry), &OpenAiDefaults::default()).unwrap();
    resolved.api_key = api_key.map(SecretString::from);
    let credential = resolved.credential();
    assert_eq!(
        credential.as_ref().map(ExposeSecret::expose_secret),
        expected
    );
}

fn boundary_observation(api_base: &str) -> String {
    let entry = format!(
        "{{model_name: g, litellm_params: {{model: openai/m, api_base: '{api_base}', api_key: k}}}}"
    );
    let resolved = match ChatDeployment::resolve(&deployment(&entry), &defaults()) {
        Ok(resolved) => resolved,
        Err(error) => return error.to_string(),
    };
    let shown = format!("{resolved:?}");
    let embeddings = resolved.endpoint_for("embeddings").unwrap();
    format!(
        "base={}|endpoint={}|embeddings={}|basic={}|debug_leaks={}",
        resolved.api_base,
        resolved.endpoint,
        embeddings,
        resolved
            .authorization
            .as_ref()
            .map_or("-", |header| header.expose_secret()),
        shown.contains("s3cret") || shown.contains("dXNlcjpzM2NyZXQ=")
    )
}

#[rstest]
#[case::an_ftp_base_fails_by_key(
    "ftp://h/v1",
    "model_list entry g has an api_base that cannot be used: litellm_params.api_base uses the ftp scheme, and only http and https are supported"
)]
#[case::a_file_base_fails_by_key(
    "file:///tmp/x",
    "model_list entry g has an api_base that cannot be used: litellm_params.api_base uses the file scheme, and only http and https are supported"
)]
#[case::userinfo_leaves_the_stored_urls_and_debug(
    "http://user:s3cret@h/v1?x=1",
    "base=http://h/v1|endpoint=http://h/v1/chat/completions?x=1|embeddings=http://h/v1/embeddings|basic=Basic dXNlcjpzM2NyZXQ=|debug_leaks=false"
)]
#[case::encoded_userinfo_is_decoded_into_the_header(
    "http://us%40er:p%40ss@h/v1",
    "base=http://h/v1|endpoint=http://h/v1/chat/completions|embeddings=http://h/v1/embeddings|basic=Basic dXNAZXI6cEBzcw==|debug_leaks=false"
)]
#[case::a_private_endpoint_stays_valid(
    "http://10.0.0.5:8000/v1",
    "base=http://10.0.0.5:8000/v1|endpoint=http://10.0.0.5:8000/v1/chat/completions|embeddings=http://10.0.0.5:8000/v1/embeddings|basic=-|debug_leaks=false"
)]
fn http_boundaries_url_boundary_tests_behavior(#[case] api_base: &str, #[case] expected: &str) {
    assert_eq!(boundary_observation(api_base), expected);
}

#[derive(Default)]
struct Variables {
    asked: Mutex<Vec<String>>,
    values: BTreeMap<String, String>,
}

impl EnvironmentLookup for Variables {
    fn lookup(&self, name: &str) -> Option<String> {
        self.asked.lock().unwrap().push(name.to_owned());
        self.values.get(name).cloned()
    }
}

#[test]
fn openai_chain_row_key_still_reads_both_bases_and_the_organization() {
    let mut vars = Variables::default();
    vars.values
        .insert("OPENAI_BASE_URL".to_owned(), String::new());
    vars.values
        .insert("OPENAI_API_BASE".to_owned(), "https://second/v1".to_owned());
    let resolved = resolved_with(
        "{model_name: g, litellm_params: {model: openai/m, api_key: own}}",
        &OpenAiDefaults::default(),
        None,
        &vars,
    );
    assert_eq!(resolved.api_base, "https://second/v1");
    assert_eq!(resolved.api_key.unwrap().expose_secret(), "own");
    assert!(resolved.organization.is_none());
    assert_eq!(
        vars.asked.into_inner().unwrap(),
        ["OPENAI_BASE_URL", "OPENAI_API_BASE", "OPENAI_ORGANIZATION"]
    );
}

#[test]
fn openai_chain_settings_stop_all_three_reads() {
    let vars = Variables::default();
    let mut settings = defaults();
    settings.api_keys.insert(0, SecretString::from(""));
    let resolved = resolved_with(
        "{model_name: g, litellm_params: {model: openai/m}}",
        &settings,
        None,
        &vars,
    );
    assert_eq!(resolved.api_base, "http://settings/v2/");
    assert_eq!(resolved.organization.as_deref(), Some("org-1"));
    assert_eq!(resolved.api_key.unwrap().expose_secret(), "settings-key");
    assert!(vars.asked.into_inner().unwrap().is_empty());
}

#[test]
fn openai_chain_reads_organization_with_explicit_key_and_base() {
    let mut vars = Variables::default();
    vars.values
        .insert("OPENAI_ORGANIZATION".to_owned(), "team".to_owned());
    let resolved = resolved_with(
        "{model_name: g, litellm_params: {model: openai/m, api_key: own, api_base: 'https://own/v1'}}",
        &OpenAiDefaults::default(),
        None,
        &vars,
    );
    assert_eq!(resolved.organization.as_deref(), Some("team"));
    assert_eq!(resolved.api_base, "https://own/v1");
    assert_eq!(vars.asked.into_inner().unwrap(), ["OPENAI_ORGANIZATION"]);
}

#[test]
fn openai_chain_first_base_stops_before_api_base() {
    let mut vars = Variables::default();
    vars.values
        .insert("OPENAI_BASE_URL".to_owned(), "https://first/v1".to_owned());
    vars.values
        .insert("OPENAI_API_KEY".to_owned(), "managed".to_owned());
    let resolved = resolved_with(
        "{model_name: g, litellm_params: {model: openai/m}}",
        &OpenAiDefaults::default(),
        None,
        &vars,
    );
    assert_eq!(resolved.api_base, "https://first/v1");
    assert_eq!(resolved.api_key.unwrap().expose_secret(), "managed");
    assert_eq!(
        vars.asked.into_inner().unwrap(),
        ["OPENAI_BASE_URL", "OPENAI_ORGANIZATION", "OPENAI_API_KEY"]
    );
}

#[test]
fn openai_chain_provider_values_precede_fallbacks() {
    let mut vars = Variables::default();
    vars.values.insert(
        "LITELLM_PROXY_API_BASE".to_owned(),
        "https://proxy/v1".to_owned(),
    );
    vars.values
        .insert("LITELLM_PROXY_API_KEY".to_owned(), "proxy".to_owned());
    let resolved = resolved_with(
        "{model_name: g, litellm_params: {model: litellm_proxy/m}}",
        &OpenAiDefaults::default(),
        None,
        &vars,
    );
    assert_eq!(resolved.api_base, "https://proxy/v1");
    assert_eq!(resolved.api_key.unwrap().expose_secret(), "proxy");
    assert_eq!(
        vars.asked.into_inner().unwrap(),
        [
            "LITELLM_PROXY_API_BASE",
            "LITELLM_PROXY_API_KEY",
            "OPENAI_ORGANIZATION"
        ]
    );
}

#[test]
fn openai_chain_empty_answers_leave_the_key_and_organization_unset() {
    let vars = Variables {
        asked: Mutex::default(),
        values: BTreeMap::from([
            ("OPENAI_API_KEY".to_owned(), String::new()),
            ("OPENAI_ORGANIZATION".to_owned(), String::new()),
            ("OPENAI_API_BASE".to_owned(), String::new()),
        ]),
    };
    let resolved = resolved_with(
        "{model_name: g, litellm_params: {model: openai/m}}",
        &OpenAiDefaults::default(),
        None,
        &vars,
    );
    assert_eq!(resolved.api_base, "https://api.openai.com/v1");
    assert!(resolved.api_key.is_none());
    assert!(resolved.organization.is_none());
    assert_eq!(
        vars.asked.into_inner().unwrap(),
        [
            "OPENAI_BASE_URL",
            "OPENAI_API_BASE",
            "OPENAI_ORGANIZATION",
            "OPENAI_API_KEY"
        ]
    );
}

#[test]
fn openai_chain_explicit_credentials_skip_endpoint_keys() {
    let vars = Variables::default();
    let resolved = resolved_with(
        "{model_name: g, litellm_params: {model: user-model, api_base: 'https://api.groq.com/openai/v1', api_key: own}}",
        &OpenAiDefaults::default(),
        None,
        &vars,
    );
    assert_eq!(resolved.api_key.unwrap().expose_secret(), "own");
    assert!(vars.asked.into_inner().unwrap().is_empty());
}

fn resolved_with(
    entry: &str,
    defaults: &OpenAiDefaults,
    custom_llm_provider: Option<&str>,
    environment: &dyn EnvironmentLookup,
) -> ChatDeployment {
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
    ChatDeployment::resolve_with(&deployment(entry), defaults, custom_llm_provider, &context)
        .unwrap()
}

fn provider_observation(entry: &str, custom_llm_provider: Option<&str>) -> String {
    let resolved = resolved_with(
        entry,
        &OpenAiDefaults::default(),
        custom_llm_provider,
        &BTreeMap::new(),
    );
    match resolved.provider {
        Provider::OpenAi { model } => format!("openai:{model}"),
        Provider::Unsupported { model } => format!("unsupported:{model}"),
    }
}

#[rstest]
#[case::an_openai_prefix_strips_and_keeps_the_suffix(
    "{model_name: g, litellm_params: {model: openai/gpt-4o-2024-08-06}}",
    None,
    "openai:gpt-4o-2024-08-06"
)]
#[case::custom_llm_provider_selects_openai(
    "{model_name: g, litellm_params: {model: vendor-model}}",
    Some("openai"),
    "openai:vendor-model"
)]
#[case::another_provider_stays_unsupported(
    "{model_name: g, litellm_params: {model: groq/llama}}",
    None,
    "unsupported:groq/llama"
)]
#[case::azure_stays_unsupported(
    "{model_name: g, litellm_params: {model: azure/m}}",
    None,
    "unsupported:azure/m"
)]
#[case::a_declaration_rewrites_the_model_prefix(
    "{model_name: g, litellm_params: {model: openai/m}}",
    Some("groq"),
    "unsupported:openai/m"
)]
fn provider_resolution_tests_behavior(
    #[case] entry: &str,
    #[case] custom_llm_provider: Option<&str>,
    #[case] expected: &str,
) {
    assert_eq!(provider_observation(entry, custom_llm_provider), expected);
}

// get_llm_provider's groq key and base reach the groq deployment as completion() sends them, and stay out of Debug
#[test]
fn a_resolved_environment_credential_reaches_only_its_provider() {
    let entry = "{model_name: g, litellm_params: {model: groq/llama}}";
    let catalog = ModelCatalog::default();
    let known = BTreeSet::new();
    let custom = BTreeSet::new();
    let environment = BTreeMap::from([("GROQ_API_KEY".to_owned(), "groq-secret".to_owned())]);
    let context = ResolutionContext {
        catalog: &catalog,
        known_model_names: &known,
        custom_providers: &custom,
        environment: &environment,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    let resolved = ChatDeployment::resolve_with(
        &deployment(entry),
        &OpenAiDefaults::default(),
        None,
        &context,
    )
    .unwrap();
    assert!(matches!(resolved.provider, Provider::Unsupported { .. }));
    assert_eq!(
        resolved.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("groq-secret")
    );
    assert_eq!(resolved.api_base, "https://api.groq.com/openai/v1");
    assert!(resolved.organization.is_none());
    assert!(!format!("{resolved:?}").contains("groq-secret"));
}

// litellm.openai_key, OPENAI_API_KEY, an OPENAI_API_BASE with userinfo and OPENAI_ORGANIZATION
fn openai_chain() -> OpenAiDefaults {
    OpenAiDefaults {
        request_timeout: None,
        api_bases: vec!["http://chain-user:chain-pass@openai-env/v1".to_owned()],
        api_keys: vec![
            SecretString::from("litellm-openai-key"),
            SecretString::from("env-openai-key"),
        ],
        organization: Some("org-env".to_owned()),
        global_drop_params: false,
    }
}

// get_llm_provider's own default base stays, and nothing from the OpenAI chain reaches the deployment
#[rstest]
#[case::azure("azure/m", None, "")]
#[case::azure_text("azure_text/m", None, "")]
#[case::azure_ai("azure_ai/m", None, "")]
#[case::anthropic("anthropic/m", None, "")]
#[case::anthropic_text("anthropic_text/m", None, "")]
#[case::aiohttp_openai("aiohttp_openai/m", None, "")]
#[case::bedrock("bedrock/m", None, "")]
#[case::vertex_ai("vertex_ai/m", None, "")]
#[case::vertex_ai_beta("vertex_ai_beta/m", None, "")]
#[case::gemini("gemini/m", None, "")]
#[case::xai("xai/m", None, "https://api.x.ai/v1")]
#[case::mistral("mistral/m", None, "https://api.mistral.ai/v1")]
#[case::codestral("codestral/m", None, "https://codestral.mistral.ai/v1")]
#[case::perplexity("perplexity/m", None, "https://api.perplexity.ai")]
#[case::aleph_alpha("m", Some("aleph_alpha"), "")]
#[case::custom("custom/m", None, "")]
fn a_provider_outside_the_openai_chain_gets_no_openai_values(
    #[case] model: &str,
    #[case] custom_llm_provider: Option<&str>,
    #[case] base: &str,
) {
    let entry = format!("{{model_name: g, litellm_params: {{model: {model}}}}}");
    let resolved = resolved_with(
        &entry,
        &openai_chain(),
        custom_llm_provider,
        &BTreeMap::new(),
    );
    assert!(matches!(resolved.provider, Provider::Unsupported { .. }));
    assert_eq!(resolved.api_base, base);
    assert!(resolved.api_key.is_none());
    assert!(resolved.organization.is_none());
    assert!(resolved.authorization.is_none());
    assert!(resolved.credential().is_none());
}

#[rstest]
#[case::userinfo_becomes_its_own_basic_header(
    "azure/m",
    "http://own-user:own-pass@own/v1",
    Some("Basic b3duLXVzZXI6b3duLXBhc3M=")
)]
#[case::a_plain_base_sends_no_basic_header("perplexity/m", "http://own/v1", None)]
fn a_provider_outside_the_openai_chain_keeps_the_values_it_names(
    #[case] model: &str,
    #[case] api_base: &str,
    #[case] basic: Option<&str>,
) {
    let entry = format!(
        "{{model_name: g, litellm_params: {{model: {model}, api_base: '{api_base}', api_key: own-key}}}}"
    );
    let resolved = resolved_with(&entry, &openai_chain(), None, &BTreeMap::new());
    assert_eq!(resolved.api_base, "http://own/v1");
    assert_eq!(
        resolved.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("own-key")
    );
    assert_eq!(
        resolved
            .authorization
            .as_ref()
            .map(ExposeSecret::expose_secret),
        basic
    );
    assert!(resolved.organization.is_none());
}

#[rstest]
#[case::openai("openai/m")]
#[case::text_completion_openai("text-completion-openai/m")]
#[case::litellm_proxy("litellm_proxy/m")]
fn an_openai_chain_provider_falls_back_to_the_openai_values(#[case] model: &str) {
    let entry = format!("{{model_name: g, litellm_params: {{model: {model}}}}}");
    let resolved = resolved_with(&entry, &openai_chain(), None, &BTreeMap::new());
    assert_eq!(resolved.api_base, "http://openai-env/v1");
    assert_eq!(
        resolved.endpoint.as_str(),
        "http://openai-env/v1/chat/completions"
    );
    assert_eq!(
        resolved.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some("litellm-openai-key")
    );
    assert_eq!(
        resolved
            .authorization
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("Basic Y2hhaW4tdXNlcjpjaGFpbi1wYXNz")
    );
    assert_eq!(resolved.organization.as_deref(), Some("org-env"));
}

// completion() takes get_llm_provider's dynamic_api_key: the deployment's own key, else the provider's own variable, ahead of any OpenAI fallback
#[rstest]
#[case::perplexity("perplexity/m", None, "PERPLEXITYAI_API_KEY", "env-provider-key")]
#[case::perplexity_second_name("perplexity/m", None, "PERPLEXITY_API_KEY", "env-provider-key")]
#[case::azure_ai("azure_ai/m", None, "AZURE_AI_API_KEY", "env-provider-key")]
#[case::litellm_proxy_before_the_openai_chain(
    "litellm_proxy/m",
    None,
    "LITELLM_PROXY_API_KEY",
    "env-provider-key"
)]
#[case::the_own_key_wins("perplexity/m", Some("own-key"), "PERPLEXITYAI_API_KEY", "own-key")]
fn a_deployment_takes_the_key_get_llm_provider_resolves(
    #[case] model: &str,
    #[case] own_key: Option<&str>,
    #[case] variable: &str,
    #[case] expected: &str,
) {
    let key = own_key.map_or_else(String::new, |own| format!(", api_key: {own}"));
    let entry = format!("{{model_name: g, litellm_params: {{model: {model}{key}}}}}");
    let environment = BTreeMap::from([(variable.to_owned(), "env-provider-key".to_owned())]);
    let resolved = resolved_with(&entry, &openai_chain(), None, &environment);
    assert_eq!(
        resolved.api_key.as_ref().map(ExposeSecret::expose_secret),
        Some(expected)
    );
}

// completion() sends get_llm_provider's api_base: the deployment's own, else the provider's variable, ahead of the OpenAI bases
#[rstest]
#[case::perplexity("perplexity/m", "PERPLEXITY_API_BASE")]
#[case::litellm_proxy_before_the_openai_bases("litellm_proxy/m", "LITELLM_PROXY_API_BASE")]
fn a_deployment_takes_the_base_get_llm_provider_resolves(
    #[case] model: &str,
    #[case] variable: &str,
) {
    let entry = format!("{{model_name: g, litellm_params: {{model: {model}}}}}");
    let environment = BTreeMap::from([(variable.to_owned(), "http://env-provider/v1".to_owned())]);
    let resolved = resolved_with(&entry, &openai_chain(), None, &environment);
    assert_eq!(resolved.api_base, "http://env-provider/v1");
    assert_eq!(
        resolved.endpoint.as_str(),
        "http://env-provider/v1/chat/completions"
    );
}

// LiteLLM's router writes the deployment's litellm_params under the request's kwargs, so a request's own flag wins
#[rstest]
#[case::unset_request_takes_the_flag(true, r#"{"model":"g","messages":[]}"#, Some(true))]
#[case::request_false_wins(
    true,
    r#"{"model":"g","messages":[],"use_xai_oauth":false}"#,
    Some(false)
)]
#[case::false_flag_writes_nothing(false, r#"{"model":"g","messages":[]}"#, None)]
fn merged_request_carries_the_deployment_oauth_flag(
    #[case] flag: bool,
    #[case] body: &str,
    #[case] expected: Option<bool>,
) {
    let entry = "{model_name: g, litellm_params: {model: xai/grok-4}}";
    let mut resolved = ChatDeployment::resolve(&deployment(entry), &defaults()).unwrap();
    resolved.use_xai_oauth = flag;
    let request = ChatRequest::parse(body.as_bytes()).unwrap();
    let merged = merged_request(&resolved, &request);
    let written = merged
        .passthrough
        .get("use_xai_oauth")
        .and_then(Value::as_bool);
    assert_eq!(written, expected);
}

// main.py dispatches on the renamed provider, so the stored model carries the slug get_llm_provider returned
#[test]
fn model_set_renames() {
    let catalog = BundledCatalog::default().get();
    let mut sets = ModelSets::default();
    sets.add_known_models(&catalog);
    let names = BTreeSet::new();
    let environment = BTreeMap::new();
    let observe = |entry: &str, custom: Option<&str>, policies: &ProviderPolicies| {
        let context = ResolutionContext {
            catalog: &catalog,
            known_model_names: &names,
            custom_providers: &names,
            environment: &environment,
            registry: JSONProviderRegistry::default(),
            policies: policies.clone(),
            globals: GlobalCredentials::default(),
        };
        let defaults = OpenAiDefaults::default();
        let resolved =
            ChatDeployment::resolve_with(&deployment(entry), &defaults, custom, &context).unwrap();
        let Provider::Unsupported { model } = resolved.provider else {
            panic!("{entry} has no OpenAI identity");
        };
        (model, resolved.api_base)
    };
    let filled = ProviderPolicies::from(Arc::new(sets));
    let empty = ProviderPolicies::default();
    let base = "https://res.openai.azure.com/";
    let azure_ai = format!(
        "{{model_name: g, litellm_params: {{model: azure_ai/gpt-4o, api_base: '{base}'}}}}"
    );
    let declared =
        format!("{{model_name: g, litellm_params: {{model: openai/gpt-4o, api_base: '{base}'}}}}");
    let jamba = "{model_name: g, litellm_params: {model: ai21/jamba-1.5-mini}}";
    let cohere = "{model_name: g, litellm_params: {model: cohere/command-r}}";
    assert_eq!(
        observe(&azure_ai, None, &filled),
        ("azure/gpt-4o".to_owned(), base.to_owned())
    );
    assert_eq!(observe(&azure_ai, None, &empty).0, "azure_ai/gpt-4o");
    assert_eq!(
        observe(&declared, Some("azure_ai"), &filled).0,
        "azure/openai/gpt-4o"
    );
    assert_eq!(
        observe(&declared, Some("azure_ai"), &empty).0,
        "openai/gpt-4o"
    );
    let studio = "https://api.ai21.com/studio/v1".to_owned();
    assert_eq!(
        observe(jamba, None, &filled),
        ("ai21_chat/jamba-1.5-mini".to_owned(), studio)
    );
    assert_eq!(
        observe(jamba, None, &empty),
        ("ai21/jamba-1.5-mini".to_owned(), String::new())
    );
    assert_eq!(observe(cohere, None, &filled).0, "cohere/command-r");
    assert_eq!(observe(cohere, None, &empty).0, "cohere/command-r");
}
