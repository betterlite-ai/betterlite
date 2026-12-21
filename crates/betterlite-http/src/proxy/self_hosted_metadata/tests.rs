#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_models::catalog::{ModelCatalog, UnknownFields};
use betterlite_models::catalog_generalizations::CatalogGeneralizations;
use betterlite_models::lemonade_model_metadata::ModelInfoReplyError;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_metadata_resolution::dynamic::DynamicMetadataSource as _;
use betterlite_models::model_metadata_resolution::error::ModelMetadataError;
use betterlite_models::model_metadata_resolution::hf_config::HfConfigClient;
use betterlite_models::model_metadata_resolution::names::{ModelCostMap, NameNormalizers};
use betterlite_models::model_metadata_resolution::{
    MetadataEnvironment, MetadataRequest, get_model_info_helper,
};
use betterlite_models::ollama_model_metadata::reply::OllamaMetadataError;
use betterlite_models::provider_metadata_factory::adapters::DynamicModelInfo;
use betterlite_models::resolution::CatalogTables;
use futures_util::FutureExt as _;
use rstest::rstest;
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::value::RawValue;

use super::{SelfHostedCredentials, SelfHostedMetadata, SelfHostedMetadataError};
use crate::proxy::ProxiedClient;
use crate::proxy::model_info::MODEL_INFO_TIMEOUT;
use crate::proxy::tests::{Server, default_client, reply, serve};

const NORMALIZERS: NameNormalizers = NameNormalizers {
    bedrock_base_model: plain_model,
    bedrock_routing_prefix: plain_model,
    mantle_region_split: plain_region,
};

#[derive(Debug, Deserialize)]
struct Record {
    key: String,
    litellm_provider: String,
    mode: String,
    #[serde(default)]
    supports_function_calling: Option<bool>,
    #[serde(default)]
    max_tokens: Option<i64>,
    #[serde(default)]
    max_input_tokens: Option<i64>,
    #[serde(default)]
    max_output_tokens: Option<i64>,
}

fn plain_model(model: &str) -> String {
    model.to_owned()
}

fn plain_region(model: &str) -> (Option<&str>, &str) {
    (None, model)
}

fn credentials_for(source: &str, environment: &[(&str, &str)]) -> SelfHostedCredentials {
    let lookup = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<String, String>>();
    let config = ConfigLoader { lookup }.load(source).expect("the config");
    SelfHostedCredentials::from_config(&config)
}

fn metadata_source<'call>(
    client: &'call ProxiedClient,
    credentials: &'call SelfHostedCredentials,
    known: &'call ModelCostMap,
) -> SelfHostedMetadata<'call> {
    SelfHostedMetadata {
        client,
        credentials,
        known: &known.entries,
    }
}

fn base_url(server: &Server) -> String {
    server.base.as_str().trim_end_matches('/').to_owned()
}

fn json_reply(status: &str, body: &str) -> Vec<u8> {
    let length = format!("content-length: {}", body.len());
    reply(
        &[status, "content-type: application/json", length.as_str()],
        body.as_bytes(),
    )
}

fn heads(server: &Server) -> Vec<String> {
    server.heads.lock().unwrap().clone()
}

fn only_head(server: &Server) -> String {
    let requests = heads(server);
    assert_eq!(requests.len(), 1);
    requests.first().cloned().unwrap()
}

fn assert_no_request(server: &Server) {
    assert!(heads(server).is_empty());
    assert_eq!(server.connections.load(Ordering::SeqCst), 0);
}

fn has_bearer(head: &str, key: &str) -> bool {
    head.to_lowercase()
        .contains(&format!("authorization: bearer {}", key.to_lowercase()))
}

fn parse_record(raw: &RawValue) -> Record {
    serde_json::from_str(raw.get()).expect("the model info record")
}

fn dynamic(
    source: &SelfHostedMetadata<'_>,
    adapter: DynamicModelInfo,
    model: &str,
) -> Result<Option<Box<RawValue>>, SelfHostedMetadataError> {
    dynamic_at(source, adapter, model, None, None)
}

fn dynamic_at(
    source: &SelfHostedMetadata<'_>,
    adapter: DynamicModelInfo,
    model: &str,
    api_base: Option<&str>,
    api_key: Option<&str>,
) -> Result<Option<Box<RawValue>>, SelfHostedMetadataError> {
    let key = api_key.map(SecretString::from);
    source
        .get_model_info(adapter, model, api_base, key.as_ref())
        .now_or_never()
        .expect("the lookup finishes in one poll")
}

async fn resolve_through_helper(
    source: &SelfHostedMetadata<'_>,
    client: &ProxiedClient,
    cost_map: &ModelCostMap,
    model: &str,
    provider: &str,
) -> Result<Box<RawValue>, ModelMetadataError> {
    let tables = CatalogTables::new(Arc::new(
        ModelCatalog::parse(b"{}", UnknownFields::Reject).unwrap(),
    ));
    let resolution = tables.context();
    let generalizations = CatalogGeneralizations::default();
    let environment = MetadataEnvironment {
        model_cost: &cost_map.entries,
        vertex: &cost_map.vertex,
        generalizations: &generalizations,
        resolution: &resolution,
        normalizers: NORMALIZERS,
    };
    let request = MetadataRequest {
        model,
        custom_llm_provider: Some(provider),
        api_base: None,
        api_key: None,
    };
    let hf = HfConfigClient {
        client: ProxiedClient::clone(client),
        base_url: String::new(),
    };
    let mut keys = ModelCostKeys::default();
    get_model_info_helper(&request, &environment, &mut keys, source, &hf).await
}

#[test]
fn dynamic_metadata_deadline_matches_litellm_request_timeout() {
    assert_eq!(MODEL_INFO_TIMEOUT, Duration::from_mins(100));
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_ollama_show_posts_model_and_reads_limits() {
    let body = r#"{"template":"tools","model_info":{"llama.context_length":4096}}"#;
    let server = serve(json_reply("200 OK", body), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for("", &[("OLLAMA_API_BASE", base.as_str())]);
    let known = ModelCostMap::parse(b"{}").unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let raw = dynamic(&source, DynamicModelInfo::Ollama, "ollama/test-runtime")
        .unwrap()
        .unwrap();
    let record = parse_record(&raw);
    assert_eq!(record.key, "test-runtime");
    assert_eq!(record.litellm_provider, "ollama");
    assert_eq!(record.mode, "chat");
    assert_eq!(record.supports_function_calling, Some(true));
    assert_eq!(record.max_tokens, Some(4096));
    assert_eq!(record.max_input_tokens, Some(4096));
    assert_eq!(record.max_output_tokens, Some(4096));
    let head = only_head(&server);
    assert!(head.starts_with("POST /api/show HTTP/1.1\r\n"), "{head}");
    assert!(
        head.to_lowercase()
            .contains("content-type: application/json"),
        "{head}"
    );
    assert!(head.ends_with(r#"{"name":"test-runtime"}"#), "{head}");
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_ollama_ambient_key_is_sent_without_passed_base() {
    let server = serve(json_reply("200 OK", "{}"), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for(
        "",
        &[
            ("OLLAMA_API_BASE", base.as_str()),
            ("OLLAMA_API_KEY", "env-key"),
        ],
    );
    let known = ModelCostMap::parse(b"{}").unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let ambient = dynamic(&source, DynamicModelInfo::Ollama, "test-runtime").unwrap();
    assert!(ambient.is_some());
    let supplied_base = dynamic_at(
        &source,
        DynamicModelInfo::Ollama,
        "test-runtime",
        Some(base.as_str()),
        None,
    )
    .unwrap();
    assert!(supplied_base.is_some());
    let requests = heads(&server);
    assert_eq!(requests.len(), 2);
    assert!(has_bearer(&requests[0], "env-key"), "{}", requests[0]);
    assert!(!requests[1].to_lowercase().contains("authorization:"));
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_ollama_explicit_key_is_sent() {
    let server = serve(json_reply("200 OK", "{}"), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for(
        "",
        &[
            ("OLLAMA_API_BASE", base.as_str()),
            ("OLLAMA_API_KEY", "env-key"),
        ],
    );
    let known = ModelCostMap::parse(b"{}").unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let without_base = dynamic_at(
        &source,
        DynamicModelInfo::Ollama,
        "test-runtime",
        None,
        Some("explicit-key"),
    )
    .unwrap();
    assert!(without_base.is_some());
    let with_base = dynamic_at(
        &source,
        DynamicModelInfo::Ollama,
        "test-runtime",
        Some(base.as_str()),
        Some("explicit-key"),
    )
    .unwrap();
    assert!(with_base.is_some());
    let requests = heads(&server);
    assert_eq!(requests.len(), 2);
    assert!(has_bearer(&requests[0], "explicit-key"), "{}", requests[0]);
    assert!(has_bearer(&requests[1], "explicit-key"), "{}", requests[1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_ollama_openai_key_is_never_sent() {
    let server = serve(json_reply("200 OK", "{}"), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for(
        "litellm_settings:\n  openai_key: sk-openai\n",
        &[("OLLAMA_API_BASE", base.as_str())],
    );
    assert!(credentials.globals.openai_key.is_none());
    assert!(credentials.globals.secret_manager_api_key.is_none());
    let known = ModelCostMap::parse(b"{}").unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let info = dynamic(&source, DynamicModelInfo::Ollama, "test-runtime").unwrap();
    assert!(info.is_some());
    let head = only_head(&server);
    assert!(head.starts_with("POST /api/show HTTP/1.1\r\n"), "{head}");
    assert!(!head.to_lowercase().contains("authorization:"), "{head}");
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_ollama_litellm_api_key_is_sent() {
    let server = serve(json_reply("200 OK", "{}"), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for(
        "litellm_settings:\n  api_key: sk-global\n",
        &[("OLLAMA_API_BASE", base.as_str())],
    );
    let known = ModelCostMap::parse(b"{}").unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let info = dynamic(&source, DynamicModelInfo::Ollama, "test-runtime").unwrap();
    assert!(info.is_some());
    let head = only_head(&server);
    assert!(has_bearer(&head, "sk-global"), "{head}");
}

#[rstest]
#[case::ollama_prefix("ollama/known-model")]
#[case::bare_model("KNOWN-MODEL")]
#[case::ollama_chat_prefix("ollama_chat/Known-Model")]
#[tokio::test(flavor = "multi_thread")]
async fn dynamic_ollama_known_model_skips_request(#[case] model: &str) {
    let server = serve(json_reply("200 OK", "{}"), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for("", &[("OLLAMA_API_BASE", base.as_str())]);
    let known = ModelCostMap::parse(br#"{"OLLAMA/KNOWN-MODEL":{}}"#).unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let info = dynamic(&source, DynamicModelInfo::Ollama, model).unwrap();
    assert!(info.is_none(), "{model}");
    assert_no_request(&server);
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_lemonade_get_quotes_model_without_sentinel_auth() {
    let body = r#"{"max_input_tokens":8192,"max_output_tokens":2048}"#;
    let server = serve(json_reply("200 OK", body), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for("", &[("LEMONADE_API_BASE", base.as_str())]);
    let known = ModelCostMap::parse(b"{}").unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let raw = dynamic(
        &source,
        DynamicModelInfo::Lemonade,
        "lemonade/team/test-runtime",
    )
    .unwrap()
    .unwrap();
    let record = parse_record(&raw);
    assert_eq!(record.key, "lemonade/team/test-runtime");
    assert_eq!(record.litellm_provider, "lemonade");
    assert_eq!(record.mode, "chat");
    assert_eq!(record.max_tokens, Some(2048));
    assert_eq!(record.max_input_tokens, Some(8192));
    assert_eq!(record.max_output_tokens, Some(2048));
    let head = only_head(&server);
    assert!(
        head.starts_with("GET /models/team%2Ftest-runtime HTTP/1.1\r\n"),
        "{head}"
    );
    assert!(!head.to_lowercase().contains("authorization:"), "{head}");
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_lemonade_keys_and_base_rules() {
    let server = serve(json_reply("200 OK", "{}"), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for(
        "litellm_settings:\n  lemonade_key: sk-lemonade\n",
        &[("LEMONADE_API_BASE", base.as_str())],
    );
    let known = ModelCostMap::parse(b"{}").unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let ambient = dynamic(&source, DynamicModelInfo::Lemonade, "team/test-runtime").unwrap();
    assert!(ambient.is_some());
    let supplied_base = dynamic_at(
        &source,
        DynamicModelInfo::Lemonade,
        "team/test-runtime",
        Some(base.as_str()),
        None,
    )
    .unwrap();
    assert!(supplied_base.is_some());
    let explicit = dynamic_at(
        &source,
        DynamicModelInfo::Lemonade,
        "team/test-runtime",
        None,
        Some("sk-explicit"),
    )
    .unwrap();
    assert!(explicit.is_some());
    let requests = heads(&server);
    assert_eq!(requests.len(), 3);
    assert!(has_bearer(&requests[0], "sk-lemonade"), "{}", requests[0]);
    assert!(!requests[1].to_lowercase().contains("authorization:"));
    assert!(has_bearer(&requests[2], "sk-explicit"), "{}", requests[2]);
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_lemonade_env_key_is_sent() {
    let server = serve(json_reply("200 OK", "{}"), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for(
        "",
        &[
            ("LEMONADE_API_BASE", base.as_str()),
            ("LEMONADE_API_KEY", "sk-env"),
        ],
    );
    let known = ModelCostMap::parse(b"{}").unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let info = dynamic(&source, DynamicModelInfo::Lemonade, "team/test-runtime").unwrap();
    assert!(info.is_some());
    let head = only_head(&server);
    assert!(has_bearer(&head, "sk-env"), "{head}");
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_ollama_non_2xx_returns_default_record() {
    let body = r#"{"template":"tools","model_info":{"llama.context_length":4096}}"#;
    let server = serve(
        json_reply("500 Internal Server Error", body),
        Duration::ZERO,
    )
    .await;
    let base = base_url(&server);
    let credentials = credentials_for("", &[("OLLAMA_API_BASE", base.as_str())]);
    let known = ModelCostMap::parse(b"{}").unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let raw = dynamic(&source, DynamicModelInfo::Ollama, "ollama/test-runtime")
        .unwrap()
        .unwrap();
    let record = parse_record(&raw);
    assert_eq!(record.key, "test-runtime");
    assert_eq!(record.litellm_provider, "ollama");
    assert_eq!(record.mode, "chat");
    assert_eq!(record.supports_function_calling, None);
    assert_eq!(record.max_tokens, None);
    assert_eq!(record.max_input_tokens, None);
    assert_eq!(record.max_output_tokens, None);
    assert_eq!(heads(&server).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_lemonade_non_2xx_returns_default_record() {
    let body = r#"{"max_input_tokens":8192,"max_output_tokens":2048}"#;
    let server = serve(json_reply("503 Service Unavailable", body), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for("", &[("LEMONADE_API_BASE", base.as_str())]);
    let known = ModelCostMap::parse(b"{}").unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let raw = dynamic(
        &source,
        DynamicModelInfo::Lemonade,
        "lemonade/team/test-runtime",
    )
    .unwrap()
    .unwrap();
    let record = parse_record(&raw);
    assert_eq!(record.key, "lemonade/team/test-runtime");
    assert_eq!(record.litellm_provider, "lemonade");
    assert_eq!(record.mode, "chat");
    assert_eq!(record.max_tokens, None);
    assert_eq!(record.max_input_tokens, None);
    assert_eq!(record.max_output_tokens, None);
    assert_eq!(heads(&server).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_decode_failure_returns_error() {
    let server = serve(json_reply("200 OK", "[]"), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for(
        "",
        &[
            ("OLLAMA_API_BASE", base.as_str()),
            ("LEMONADE_API_BASE", base.as_str()),
        ],
    );
    let known = ModelCostMap::parse(b"{}").unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let ollama = dynamic(&source, DynamicModelInfo::Ollama, "ollama/test-runtime").unwrap_err();
    assert!(matches!(
        ollama,
        SelfHostedMetadataError::Ollama(OllamaMetadataError::Reply { .. })
    ));
    let lemonade = dynamic(
        &source,
        DynamicModelInfo::Lemonade,
        "lemonade/team/test-runtime",
    )
    .unwrap_err();
    assert!(matches!(
        lemonade,
        SelfHostedMetadataError::Lemonade(ModelInfoReplyError::NotObject)
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_ollama_decode_failure_falls_back_to_cost_map() {
    let server = serve(json_reply("200 OK", "[]"), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for("", &[("OLLAMA_API_BASE", base.as_str())]);
    let known = ModelCostMap::parse(b"{}").unwrap();
    let cost_map = ModelCostMap::parse(
        br#"{"ollama/test-runtime":{"litellm_provider":"ollama","mode":"chat","input_cost_per_token":1,"output_cost_per_token":2}}"#,
    )
    .unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let raw = resolve_through_helper(&source, &client, &cost_map, "ollama/test-runtime", "ollama")
        .await
        .unwrap();
    let record = parse_record(&raw);
    assert_eq!(record.key, "ollama/test-runtime");
    assert_eq!(record.litellm_provider, "ollama");
    assert_eq!(record.max_tokens, None);
    assert_eq!(heads(&server).len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn dynamic_openai_model_sends_nothing() {
    let server = serve(json_reply("200 OK", "{}"), Duration::ZERO).await;
    let base = base_url(&server);
    let credentials = credentials_for(
        "",
        &[
            ("OLLAMA_API_BASE", base.as_str()),
            ("LEMONADE_API_BASE", base.as_str()),
        ],
    );
    let known = ModelCostMap::parse(b"{}").unwrap();
    let cost_map = ModelCostMap::parse(
        br#"{"openai/gpt-4o":{"litellm_provider":"openai","mode":"chat","input_cost_per_token":1,"output_cost_per_token":2}}"#,
    )
    .unwrap();
    let client = default_client();
    let source = metadata_source(&client, &credentials, &known);
    let raw = resolve_through_helper(&source, &client, &cost_map, "openai/gpt-4o", "openai")
        .await
        .unwrap();
    let record = parse_record(&raw);
    assert_eq!(record.key, "openai/gpt-4o");
    assert_eq!(record.litellm_provider, "openai");
    assert_no_request(&server);
}
