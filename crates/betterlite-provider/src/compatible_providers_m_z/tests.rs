#![cfg(test)]

use crate::compatible_providers::Compatible;
use crate::operation::{ChatOperation, EmbeddingOperation, OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedChat, PreparedRequest};
use crate::provider::Adapter as _;
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use betterlite_prompts::arguments::json::{Json, Object};
use rstest::rstest;
use secrecy::ExposeSecret as _;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

fn deployment(source: &str, environment: &[(&str, &str)], params: &str) -> Deployment {
    let catalog = Arc::new(ModelCatalog::default());
    deployment_with_catalog(source, environment, params, catalog)
}

fn deployment_with_catalog(
    source: &str,
    environment: &[(&str, &str)],
    params: &str,
    catalog: Arc<ModelCatalog>,
) -> Deployment {
    let lookup = environment
        .iter()
        .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let config = ConfigLoader { lookup }.load(source).unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let runtime = RegionalRuntime::new(
        &config,
        &client,
        catalog,
        Arc::new(config.sections.user_url_policy.clone()),
    )
    .unwrap();
    let mut resolved = Deployment::from_params(serde_json::from_str(params).unwrap()).unwrap();
    resolved.regional = Some(Arc::new(runtime));
    resolved
}

fn model_catalog(capability: bool) -> Arc<ModelCatalog> {
    let source = format!(
        r#"{{"sambanova/llama":{{"litellm_provider":"sambanova","mode":"chat","supports_function_calling":{capability}}}}}"#
    );
    Arc::new(ModelCatalog::parse(source.as_bytes(), UnknownFields::Reject).unwrap())
}

fn reasoning_catalog() -> Arc<ModelCatalog> {
    let source =
        r#"{"zai/glm-4":{"litellm_provider":"zai","mode":"chat","supports_reasoning":true}}"#;
    Arc::new(ModelCatalog::parse(source.as_bytes(), UnknownFields::Reject).unwrap())
}

fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

fn prepared(slug: &str, operation: &OperationRequest, deployment: &Deployment) -> PreparedRequest {
    Compatible::from_slug(slug)
        .unwrap()
        .prepare(operation, deployment, &catalog())
        .unwrap()
}

fn chat_operation(deployment: &Deployment, body: &str) -> ChatOperation {
    ChatOperation {
        model: deployment.model.clone(),
        request: serde_json::from_str(body).unwrap(),
        control: ControlOptions::default(),
    }
}

fn chat(slug: &str, deployment: &Deployment, body: &str, streaming: bool) -> PreparedChat {
    let operation = chat_operation(deployment, body);
    let request = if streaming {
        OperationRequest::Stream(Box::new(operation))
    } else {
        OperationRequest::Chat(Box::new(operation))
    };
    let sent = prepared(slug, &request, deployment);
    let (PreparedRequest::Chat(result) | PreparedRequest::Stream(result)) = sent else {
        panic!("the {slug} chat request prepared as something else");
    };
    *result
}

fn embedding_operation(deployment: &Deployment, body: &str) -> EmbeddingOperation {
    EmbeddingOperation {
        model: deployment.model.clone(),
        request: serde_json::from_str(body).unwrap(),
    }
}

fn embedding(slug: &str, deployment: &Deployment, body: &str) -> PreparedChat {
    let operation = OperationRequest::Embedding(Box::new(embedding_operation(deployment, body)));
    let PreparedRequest::Embedding(embedded) = prepared(slug, &operation, deployment) else {
        panic!("the {slug} embedding request prepared as something else");
    };
    *embedded
}

fn chat_error(slug: &str, deployment: &Deployment, body: &str) -> OperationError {
    let operation = OperationRequest::Chat(Box::new(chat_operation(deployment, body)));
    Compatible::from_slug(slug)
        .unwrap()
        .prepare(&operation, deployment, &catalog())
        .unwrap_err()
}

fn body(prepared: &PreparedChat) -> Object {
    serde_json::from_slice(&prepared.http.body).unwrap()
}

fn message_text(value: Option<&Json>) -> &str {
    let Some(Json::Text(text)) = value else {
        panic!("the value is not text: {value:?}");
    };
    text
}

fn list(value: Option<&Json>) -> &[Json] {
    let Some(Json::List(items)) = value else {
        panic!("the value is not a list: {value:?}");
    };
    items
}

fn object(value: &Json) -> &Object {
    let Json::Object(fields) = value else {
        panic!("the value is not an object: {value:?}");
    };
    fields
}

#[rstest]
#[case::maritalk("maritalk")]
#[case::nadir("nadir")]
#[case::ovhcloud("ovhcloud")]
#[case::moonshot("moonshot")]
#[case::morph("morph")]
#[case::nebius("nebius")]
#[case::novita("novita")]
#[case::nscale("nscale")]
#[case::v0("v0")]
#[case::wandb("wandb")]
#[case::zai("zai")]
#[case::meta_llama("meta_llama")]
#[case::sambanova("sambanova")]
#[case::sail("sail")]
fn registers_compatible_hosts(#[case] slug: &str) {
    let adapter = Compatible::from_slug(slug).unwrap();
    assert_eq!(adapter.provider.to_string(), slug);
}

#[tokio::test]
async fn runtime_carries_loaded_settings() {
    let config = ConfigLoader { lookup: BTreeMap::<String, String>::new() }
        .load("litellm_settings:\n  maritalk_key: fixture-maritalk\n  ovhcloud_key: fixture-ovhcloud\n  drop_params: true\n")
        .unwrap();
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let client = ProxiedClient::outbound(&Arc::new(policy)).unwrap();
    let runtime = RegionalRuntime::new(
        &config,
        &client,
        Arc::new(ModelCatalog::default()),
        Arc::new(config.sections.user_url_policy.clone()),
    )
    .unwrap();
    assert_eq!(
        runtime
            .compatible_m_z
            .maritalk_key
            .as_ref()
            .unwrap()
            .expose_secret(),
        "fixture-maritalk"
    );
    assert_eq!(
        runtime
            .compatible_m_z
            .ovhcloud_key
            .as_ref()
            .unwrap()
            .expose_secret(),
        "fixture-ovhcloud"
    );
    assert!(runtime.compatible_m_z.drop_params);
}

#[test]
fn a_to_l_hosts_stay_on_b038_binding() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"deepseek-chat","api_base":"https://mock.test/v1","api_key":"fixture-key"}"#,
    );
    let operation = OperationRequest::Chat(Box::new(ChatOperation {
        model: selected.model.clone(),
        request: serde_json::from_str(r#"{"messages":[{"role":"user","content":"hi"}]}"#).unwrap(),
        control: ControlOptions::default(),
    }));
    assert!(matches!(
        prepared("deepseek", &operation, &selected),
        PreparedRequest::Compatible(_)
    ));
}

#[test]
fn maritalk_setting_key_beats_environment_and_keeps_stream_flag() {
    let selected = deployment(
        "litellm_settings:\n  maritalk_key: fixture-maritalk\n",
        &[
            ("MARITALK_API_KEY", "environment-key"),
            ("MARITALK_API_BASE", "https://maritalk.test/api"),
        ],
        r#"{"model":"sabia"}"#,
    );
    let prepared = chat(
        "maritalk",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://maritalk.test/api/chat/completions"
    );
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer fixture-maritalk"
    );
    assert!(!format!("{prepared:?}").contains("fixture-maritalk"));
    let body = body(&prepared);
    assert_eq!(body.get("stream"), Some(&Json::Bool(false)));
    assert!(body.get("stream_options").is_none());
}

#[test]
fn maritalk_explicit_key_and_base_win() {
    let selected = deployment(
        "litellm_settings:\n  maritalk_key: fixture-maritalk\n",
        &[("MARITALK_API_BASE", "https://maritalk.test/api")],
        r#"{"model":"sabia","api_base":"https://mock.test/v1","api_key":"explicit-key"}"#,
    );
    let prepared = chat(
        "maritalk",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://mock.test/v1/chat/completions"
    );
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer explicit-key"
    );
}

#[test]
fn maritalk_without_any_key_is_rejected() {
    let selected = deployment("", &[], r#"{"model":"sabia"}"#);
    let error = chat_error(
        "maritalk",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
    );
    assert!(matches!(error, OperationError::MissingApiKey));
}

#[test]
fn maritalk_ignores_litellm_headers() {
    let selected = deployment(
        "litellm_settings:\n  maritalk_key: fixture-maritalk\n  headers:\n    x-tenant: tenant\n",
        &[],
        r#"{"model":"sabia","api_base":"https://mock.test/v1"}"#,
    );
    let prepared = chat(
        "maritalk",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert!(prepared.http.headers.get("x-tenant").is_none());
    assert_eq!(
        prepared.http.headers.get("content-type").unwrap(),
        "application/json"
    );
}

#[test]
fn maritalk_runs_the_openai_like_transform_and_forwards_params() {
    let selected = deployment(
        "litellm_settings:\n  maritalk_key: fixture-maritalk\n",
        &[],
        r#"{"model":"sabia","api_base":"https://mock.test/v1"}"#,
    );
    let prepared = chat(
        "maritalk",
        &selected,
        r#"{"messages":[{"role":"user","content":[{"type":"text","text":"hi","cache_control":{"type":"ephemeral"}},{"type":"image_url","image_url":"https://img.test/cat.png"}],"cache_control":{"type":"ephemeral"}}],"tools":[{"type":"function","function":{"name":"f","parameters":{}},"cache_control":{"type":"ephemeral"}}],"tool_choice":"auto"}"#,
        false,
    );
    let prepared_body = body(&prepared);
    let messages = list(prepared_body.get("messages"));
    let message = object(&messages[0]);
    assert!(message.contains_key("cache_control"));
    let parts = list(message.get("content"));
    assert_eq!(parts.len(), 2);
    assert!(object(&parts[0]).contains_key("cache_control"));
    let image = object(&object(&parts[1])["image_url"]);
    assert_eq!(
        image.get("url"),
        Some(&Json::Text(String::from("https://img.test/cat.png")))
    );
    let tools = list(prepared_body.get("tools"));
    assert!(object(&tools[0]).contains_key("cache_control"));
    let without_tools = chat(
        "maritalk",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"tool_choice":"required"}"#,
        false,
    );
    assert_eq!(
        body(&without_tools).get("tool_choice"),
        Some(&Json::Text(String::from("required")))
    );
}

#[test]
fn sail_resolves_its_descriptor_environment() {
    let selected = deployment(
        "",
        &[
            ("SAIL_API_KEY", "environment-key"),
            ("SAIL_API_BASE", "https://sail.test/v1"),
        ],
        r#"{"model":"sail-model"}"#,
    );
    let prepared = chat(
        "sail",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://sail.test/v1/chat/completions"
    );
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer environment-key"
    );
}

#[test]
fn nadir_base_from_environment_and_headers_from_litellm() {
    let selected = deployment(
        "litellm_settings:\n  headers:\n    x-tenant: tenant\n",
        &[("NADIR_API_BASE", "https://nadir.test/v1")],
        r#"{"model":"nadir-model"}"#,
    );
    let prepared = chat(
        "nadir",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://nadir.test/v1/chat/completions"
    );
    assert_eq!(prepared.http.headers.get("x-tenant").unwrap(), "tenant");
    assert!(prepared.http.headers.get("authorization").is_none());
    assert_eq!(
        prepared.http.headers.get("content-type").unwrap(),
        "application/json"
    );
}

#[test]
fn nadir_context_headers_replace_litellm_headers() {
    let selected = deployment(
        "litellm_settings:\n  headers:\n    x-tenant: tenant\n",
        &[],
        r#"{"model":"nadir-model","api_base":"https://mock.test/v1","api_key":"nadir-key"}"#,
    );
    let prepared = chat(
        "nadir",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"extra_headers":{"x-context":"context"}}"#,
        false,
    );
    assert_eq!(prepared.http.headers.get("x-context").unwrap(), "context");
    assert!(prepared.http.headers.get("x-tenant").is_none());
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer nadir-key"
    );
}

#[test]
fn ovhcloud_chat_prefers_its_own_key_and_context_headers_only() {
    let selected = deployment(
        "litellm_settings:\n  ovhcloud_key: fixture-ovhcloud\n  headers:\n    x-tenant: tenant\n",
        &[
            ("OVHCLOUD_API_KEY", "environment-key"),
            ("OVHCLOUD_API_BASE", "https://ovh.test/v1"),
        ],
        r#"{"model":"ovh-model"}"#,
    );
    let prepared = chat(
        "ovhcloud",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"extra_headers":{"x-context":"context"}}"#,
        false,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://ovh.test/v1/chat/completions"
    );
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer fixture-ovhcloud"
    );
    assert_eq!(prepared.http.headers.get("x-context").unwrap(), "context");
    assert!(prepared.http.headers.get("x-tenant").is_none());
}

#[test]
fn novita_requires_its_key_and_marks_its_source() {
    let missing = deployment("", &[], r#"{"model":"novita-model"}"#);
    let error = chat_error(
        "novita",
        &missing,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
    );
    assert!(error.to_string().contains("Missing Novita AI API Key"));
    let selected = deployment(
        "",
        &[("NOVITA_API_KEY", "environment-key")],
        r#"{"model":"novita-model"}"#,
    );
    let prepared = chat(
        "novita",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer environment-key"
    );
    assert_eq!(
        prepared.http.headers.get("x-novita-source").unwrap(),
        "litellm"
    );
}

#[test]
fn zai_keeps_cache_control() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"glm-4","api_base":"https://zai.test/v1","api_key":"zai-key"}"#,
    );
    let prepared = chat(
        "zai",
        &selected,
        r#"{"messages":[{"role":"system","content":"You are helpful.","cache_control":{"type":"ephemeral"}},{"role":"user","content":[{"type":"text","text":"Hello","cache_control":{"type":"ephemeral"}}]}],"tools":[{"type":"function","function":{"name":"f","parameters":{"type":"object","properties":{"a":{"type":"string","pattern":"\\p{Cc}"}}}},"cache_control":{"type":"ephemeral"}}]}"#,
        false,
    );
    let body = body(&prepared);
    let messages = list(body.get("messages"));
    assert!(object(&messages[0]).contains_key("cache_control"));
    let tools = list(body.get("tools"));
    let tool = object(&tools[0]);
    assert!(tool.contains_key("cache_control"));
    let function = object(&tool["function"]);
    let parameters = object(&function["parameters"]);
    let properties = object(&parameters["properties"]);
    let property = object(&properties["a"]);
    assert_eq!(message_text(property.get("pattern")), r"\p{Cc}");
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer zai-key"
    );
}

#[test]
fn sambanova_flattens_message_content_lists() {
    let selected = deployment(
        "",
        &[("SAMBANOVA_API_KEY", "samba-key")],
        r#"{"model":"llama","api_base":"https://samba.test/v1"}"#,
    );
    let prepared = chat(
        "sambanova",
        &selected,
        r#"{"messages":[{"role":"user","content":[{"type":"text","text":"Hello"},{"type":"text","text":" world"}]}],"max_completion_tokens":16}"#,
        false,
    );
    let body = body(&prepared);
    let messages = list(body.get("messages"));
    let message = object(&messages[0]);
    assert_eq!(message_text(message.get("content")), "Hello world");
    assert_eq!(
        body.get("max_completion_tokens"),
        Some(&serde_json::from_str::<Json>("16").unwrap())
    );
}

#[test]
fn sail_translates_service_tier_and_flattens_extra_body() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"sail-model","api_base":"https://sail.test/v1","api_key":"sail-key"}"#,
    );
    let prepared = chat(
        "sail",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"service_tier":"flex","extra_body":{"custom":"value","metadata":{"trace":"t"}}}"#,
        false,
    );
    let body = body(&prepared);
    assert!(body.get("service_tier").is_none());
    assert!(body.get("extra_body").is_none());
    assert_eq!(body.get("custom"), Some(&Json::Text(String::from("value"))));
    let metadata = object(&body["metadata"]);
    assert_eq!(
        metadata.get("completion_window"),
        Some(&Json::Text(String::from("flex")))
    );
    assert_eq!(metadata.get("trace"), Some(&Json::Text(String::from("t"))));
}

#[test]
fn moonshot_turns_required_tool_choice_into_a_message() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"kimi","api_base":"https://moonshot.test/v1","api_key":"moonshot-key"}"#,
    );
    let prepared = chat(
        "moonshot",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"tool_choice":"required","tools":[{"type":"function","function":{"name":"f","parameters":{}}}]}"#,
        false,
    );
    let body = body(&prepared);
    assert!(body.get("tool_choice").is_none());
    let messages = list(body.get("messages"));
    assert_eq!(messages.len(), 2);
    let last = object(&messages[1]);
    assert_eq!(
        message_text(last.get("content")),
        "Please select a tool to handle the current issue."
    );
}

#[test]
fn maritalk_stream_request_prepares_a_stream() {
    let selected = deployment(
        "litellm_settings:\n  maritalk_key: fixture-maritalk\n",
        &[],
        r#"{"model":"sabia","api_base":"https://mock.test/v1"}"#,
    );
    let prepared = chat(
        "maritalk",
        &selected,
        r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
        true,
    );
    assert_eq!(body(&prepared).get("stream"), Some(&Json::Bool(true)));
}

#[test]
fn a_stream_asks_for_usage_only_where_stream_options_is_listed() {
    let maritalk = deployment(
        "litellm_settings:\n  maritalk_key: fixture-maritalk\n",
        &[],
        r#"{"model":"sabia","api_base":"https://mock.test/v1"}"#,
    );
    let prepared = chat(
        "maritalk",
        &maritalk,
        r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
        true,
    );
    let prepared_body = body(&prepared);
    let options = object(&prepared_body["stream_options"]);
    assert_eq!(options.get("include_usage"), Some(&Json::Bool(true)));
    let morph = deployment(
        "",
        &[],
        r#"{"model":"morph-model","api_base":"https://morph.test/v1","api_key":"morph-key"}"#,
    );
    let morph_prepared = chat(
        "morph",
        &morph,
        r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
        true,
    );
    assert!(body(&morph_prepared).get("stream_options").is_none());
}

#[test]
fn a_buffered_call_writes_the_stream_flag_only_where_the_handler_always_adds_it() {
    let message = r#"{"messages":[{"role":"user","content":"hi"}]}"#;
    let moonshot = deployment(
        "",
        &[],
        r#"{"model":"kimi-k2.5","api_base":"https://moonshot.test/v1","api_key":"moonshot-key"}"#,
    );
    let buffered = chat("moonshot", &moonshot, message, false);
    assert_eq!(body(&buffered).get("stream"), None);
    let streaming = chat("moonshot", &moonshot, message, true);
    assert_eq!(body(&streaming).get("stream"), Some(&Json::Bool(true)));
    let nadir = deployment(
        "",
        &[],
        r#"{"model":"nadir-chat","api_base":"https://nadir.test/v1","api_key":"nadir-key"}"#,
    );
    assert_eq!(
        body(&chat("nadir", &nadir, message, false)).get("stream"),
        Some(&Json::Bool(false))
    );
    let ovhcloud = deployment(
        "",
        &[],
        r#"{"model":"ovhcloud-chat","api_base":"https://ovhcloud.test/v1","api_key":"ovh-key"}"#,
    );
    assert_eq!(
        body(&chat("ovhcloud", &ovhcloud, message, false)).get("stream"),
        Some(&Json::Bool(false))
    );
}

#[test]
fn nebius_embedding_uses_environment_identity() {
    let selected = deployment(
        "",
        &[
            ("NEBIUS_API_KEY", "environment-key"),
            ("NEBIUS_API_BASE", "https://nebius.test/v1"),
        ],
        r#"{"model":"embed-model"}"#,
    );
    let prepared = embedding("nebius", &selected, r#"{"model":"alias","input":"hello"}"#);
    assert_eq!(
        prepared.http.url.as_str(),
        "https://nebius.test/v1/embeddings"
    );
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer environment-key"
    );
    let body = body(&prepared);
    assert_eq!(
        body.get("model"),
        Some(&Json::Text(String::from("embed-model")))
    );
    assert_eq!(body.get("input"), Some(&Json::Text(String::from("hello"))));
    assert_eq!(prepared.client_model.as_deref(), Some("alias"));
}

#[test]
fn wandb_embedding_keeps_its_scheme_carrying_default_base() {
    let selected = deployment(
        "",
        &[("WANDB_API_KEY", "environment-key")],
        r#"{"model":"embed-model"}"#,
    );
    let prepared = embedding("wandb", &selected, r#"{"model":"alias","input":["a","b"]}"#);
    assert_eq!(
        prepared.http.url.as_str(),
        "https://api.inference.wandb.ai/v1/embeddings"
    );
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer environment-key"
    );
}

#[test]
fn sambanova_embedding_keeps_its_own_handler() {
    let selected = deployment(
        "",
        &[("SAMBANOVA_API_KEY", "environment-key")],
        r#"{"model":"embed-model","api_base":"https://samba.test/v1"}"#,
    );
    let prepared = embedding(
        "sambanova",
        &selected,
        r#"{"model":"alias","input":["a","b"]}"#,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://samba.test/v1/embeddings"
    );
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer environment-key"
    );
    let body = body(&prepared);
    assert_eq!(
        body.get("model"),
        Some(&Json::Text(String::from("embed-model")))
    );
}

#[test]
fn sambanova_embedding_keeps_a_base_that_names_the_endpoint() {
    let selected = deployment(
        "",
        &[
            ("SAMBANOVA_API_KEY", "environment-key"),
            ("SAMBANOVA_API_BASE", "https://samba.test/v1/embeddings"),
        ],
        r#"{"model":"embed-model"}"#,
    );
    let prepared = embedding(
        "sambanova",
        &selected,
        r#"{"model":"alias","input":["a","b"]}"#,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://samba.test/v1/embeddings"
    );
}

#[test]
fn ovhcloud_embedding_does_not_read_the_chat_key() {
    let selected = deployment(
        "litellm_settings:\n  ovhcloud_key: fixture-ovhcloud\n",
        &[("OVHCLOUD_API_BASE", "https://ovh.test/v1")],
        r#"{"model":"embed-model"}"#,
    );
    let prepared = embedding(
        "ovhcloud",
        &selected,
        r#"{"model":"alias","input":"hello"}"#,
    );
    assert_eq!(prepared.http.url.as_str(), "https://ovh.test/v1/embeddings");
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer None"
    );
    let from_environment = deployment(
        "litellm_settings:\n  ovhcloud_key: fixture-ovhcloud\n",
        &[
            ("OVHCLOUD_API_KEY", "environment-key"),
            ("OVHCLOUD_API_BASE", "https://ovh.test/v1"),
        ],
        r#"{"model":"embed-model"}"#,
    );
    let environment_prepared = embedding(
        "ovhcloud",
        &from_environment,
        r#"{"model":"alias","input":"hello"}"#,
    );
    assert_eq!(
        environment_prepared
            .http
            .headers
            .get("authorization")
            .unwrap(),
        "Bearer environment-key"
    );
}

#[test]
fn other_m_to_z_embeddings_keep_the_b038_path() {
    let selected = deployment(
        "",
        &[],
        r#"{"model":"glm-embed","api_base":"https://zai.test/v1","api_key":"zai-key"}"#,
    );
    let operation = OperationRequest::Embedding(Box::new(embedding_operation(
        &selected,
        r#"{"model":"alias","input":"hello"}"#,
    )));
    let sent = prepared("zai", &operation, &selected);
    assert!(matches!(sent, PreparedRequest::Compatible(_)));
}

#[test]
fn nadir_empty_context_headers_keep_litellm_headers() {
    let selected = deployment(
        "litellm_settings:\n  headers:\n    x-tenant: tenant\n",
        &[],
        r#"{"model":"nadir-model","api_base":"https://mock.test/v1","api_key":"nadir-key"}"#,
    );
    let prepared = chat(
        "nadir",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"extra_headers":{}}"#,
        false,
    );
    assert_eq!(prepared.http.headers.get("x-tenant").unwrap(), "tenant");
}

#[test]
fn sambanova_tools_follow_the_catalog_capability() {
    let request = r#"{"messages":[{"role":"user","content":"hi"}],"tools":[{"type":"function","function":{"name":"f","parameters":{}}}]}"#;
    let params = r#"{"model":"llama","api_base":"https://samba.test/v1","api_key":"samba-key"}"#;
    let supported = deployment_with_catalog("", &[], params, model_catalog(true));
    let prepared = chat("sambanova", &supported, request, false);
    assert_eq!(list(body(&prepared).get("tools")).len(), 1);
    let unsupported = deployment_with_catalog("", &[], params, model_catalog(false));
    let error = chat_error("sambanova", &unsupported, request);
    assert!(matches!(error, OperationError::Parameters { .. }));
}

#[test]
fn sail_global_drop_params_drops_an_unknown_tier() {
    let mut selected = deployment(
        "",
        &[],
        r#"{"model":"sail-model","api_base":"https://sail.test/v1","api_key":"sail-key"}"#,
    );
    selected.global_drop_params = true;
    let prepared = chat(
        "sail",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"service_tier":"bogus"}"#,
        false,
    );
    assert!(body(&prepared).get("service_tier").is_none());
}

#[test]
fn zai_thinking_follows_the_catalog_capability() {
    let params = r#"{"model":"glm-4","api_base":"https://zai.test/v1","api_key":"zai-key"}"#;
    let request = r#"{"messages":[{"role":"user","content":"hi"}],"thinking":{"type":"enabled"}}"#;
    let bare = deployment("", &[], params);
    let error = chat_error("zai", &bare, request);
    assert!(matches!(error, OperationError::Parameters { .. }));
    let reasoned = deployment_with_catalog("", &[], params, reasoning_catalog());
    let prepared = chat("zai", &reasoned, request, false);
    let prepared_body = body(&prepared);
    let thinking = object(&prepared_body["thinking"]);
    assert_eq!(
        thinking.get("type"),
        Some(&Json::Text(String::from("enabled")))
    );
}

#[test]
fn an_explicit_content_type_is_not_replaced() {
    let lowercase = deployment(
        "litellm_settings:\n  headers:\n    content-type: text/lower\n",
        &[],
        r#"{"model":"nadir-model"}"#,
    );
    let prepared = chat(
        "nadir",
        &lowercase,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        prepared.http.headers.get("content-type").unwrap(),
        "text/lower"
    );
    let uppercase = deployment(
        "litellm_settings:\n  headers:\n    Content-Type: text/upper\n",
        &[],
        r#"{"model":"nadir-model"}"#,
    );
    let uppercase_prepared = chat(
        "nadir",
        &uppercase,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        uppercase_prepared.http.headers.get("Content-Type").unwrap(),
        "text/upper"
    );
}

#[test]
fn embedding_hosts_resolve_chat_and_embedding_identity_separately() {
    let chat_deployment = deployment(
        "litellm_settings:\n  api_base: https://global.test/v1\n",
        &[("SAMBANOVA_API_BASE", "https://env.test/v1")],
        r#"{"model":"llama"}"#,
    );
    let prepared = chat(
        "sambanova",
        &chat_deployment,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        false,
    );
    assert_eq!(
        prepared.http.url.as_str(),
        "https://env.test/v1/chat/completions"
    );
    let embedding_deployment = deployment(
        "litellm_settings:\n  api_base: https://global.test/v1\n",
        &[
            ("NEBIUS_API_BASE", "https://env.test/v1"),
            ("NEBIUS_API_KEY", "nebius-key"),
        ],
        r#"{"model":"embed-model"}"#,
    );
    let embedding_prepared = embedding(
        "nebius",
        &embedding_deployment,
        r#"{"model":"alias","input":"hello"}"#,
    );
    assert_eq!(
        embedding_prepared.http.url.as_str(),
        "https://global.test/v1/embeddings"
    );
}

#[test]
fn a_global_api_key_is_the_last_fallback_for_a_known_host() {
    let selected = deployment(
        "litellm_settings:\n  api_key: global-key\n",
        &[],
        r#"{"model":"nebius-model","api_base":"https://nebius.test/v1"}"#,
    );
    let prepared = chat(
        "nebius",
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}],"temperature":0.5,"seed":7}"#,
        false,
    );
    assert_eq!(
        prepared.http.headers.get("authorization").unwrap(),
        "Bearer global-key"
    );
    let prepared_body = body(&prepared);
    assert_eq!(
        prepared_body.get("temperature"),
        Some(&serde_json::from_str::<Json>("0.5").unwrap())
    );
    assert_eq!(
        prepared_body.get("seed"),
        Some(&serde_json::from_str::<Json>("7").unwrap())
    );
}

#[rstest]
#[case::morph_buffered("morph", false, false, Some("application/json"))]
#[case::morph_stream("morph", true, false, Some("application/json"))]
#[case::morph_experimental("morph", false, true, None)]
#[case::maritalk("maritalk", false, false, None)]
#[case::novita_stream("novita", true, false, Some("application/json"))]
fn sdk_members_accept_json(
    #[case] slug: &str,
    #[case] streamed: bool,
    #[case] experimental: bool,
    #[case] expected: Option<&str>,
) {
    let source = if slug == "maritalk" {
        "litellm_settings:\n  maritalk_key: fixture-maritalk\n"
    } else {
        ""
    };
    let flag = if experimental { "true" } else { "false" };
    let environment = [("EXPERIMENTAL_OPENAI_BASE_LLM_HTTP_HANDLER", flag)];
    let params = if slug == "maritalk" {
        r#"{"model":"sabia","api_base":"https://maritalk.test/api"}"#
    } else if slug == "novita" {
        r#"{"model":"novita-model","api_base":"https://novita.test/v1","api_key":"novita-key"}"#
    } else {
        r#"{"model":"morph-model","api_base":"https://morph.test/v1","api_key":"morph-key"}"#
    };
    let selected = deployment(source, &environment, params);
    let prepared = chat(
        slug,
        &selected,
        r#"{"messages":[{"role":"user","content":"hi"}]}"#,
        streamed,
    );
    assert_eq!(
        prepared
            .http
            .headers
            .get("accept")
            .and_then(|value| value.to_str().ok()),
        expected
    );
}

mod audio;
mod dispatch;
mod endpoints;
mod execution;
mod parameters;
mod request_headers;
