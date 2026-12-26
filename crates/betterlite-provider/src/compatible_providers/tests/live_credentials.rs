use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, PoisonError};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_models::controls::control_options::ControlOptions;
use betterlite_models::identity::provider_id::ProviderId;
use betterlite_openai::embedding::EmbeddingRequest;
use betterlite_openai::openai_base_config::CatalogCapabilities;
use http::header::AUTHORIZATION;
use rstest::rstest;
use secrecy::SecretString;

use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::operation::{ChatOperation, EmbeddingOperation, OperationError, OperationRequest};
use crate::prepared::deployment::Deployment;
use crate::prepared::{PreparedKind, PreparedRequest};
use crate::provider::{Adapter as _, Provider};
use crate::regional_host_dispatch::gateway::runtime::RegionalRuntime;
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{asked, live_runtime, manager};

use super::super::Compatible;

const NO_SETTINGS: &str = "model_list: []\n";
const GDC_MODEL: &str = "model_list:\n- model_name: alias\n  litellm_params:\n    model: gdc/gemini\n    vertex_project: tenant\n    vertex_location: region\n";
const COMETAPI_BASE: &str = "https://api.cometapi.com/v1/";
const GDC_BASE: &str = "https://gdc.example";

pub(crate) fn config(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the config")
}

pub(crate) fn catalog() -> CatalogCapabilities {
    CatalogCapabilities {
        chat_models: BTreeSet::new(),
        text_models: BTreeSet::new(),
    }
}

// a call's own deployment with an empty base, so the chains reach their variables
pub(crate) fn entry(
    model: &str,
    api_key: Option<&str>,
    runtime: &Arc<RegionalRuntime>,
) -> Deployment {
    let params = format!(r#"{{"model":"{model}"}}"#);
    let mut entry = Deployment::from_params(serde_json::from_str(&params).expect("the params"))
        .expect("the deployment");
    entry.api_base.clear();
    entry.api_key = api_key.map(SecretString::from);
    entry.regional = Some(Arc::clone(runtime));
    entry
}

pub(crate) fn chat(model: &str) -> OperationRequest {
    OperationRequest::Chat(Box::new(ChatOperation {
        model: String::from(model),
        request: serde_json::from_str(
            r#"{"model":"alias","messages":[{"role":"user","content":"hi"}]}"#,
        )
        .expect("a chat request"),
        control: ControlOptions::default(),
    }))
}

pub(crate) fn embedding(model: &str) -> OperationRequest {
    OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from(model),
        request: serde_json::from_str::<EmbeddingRequest>(r#"{"model":"client","input":"hi"}"#)
            .expect("an embedding request"),
    }))
}

pub(super) fn url_and_authorization(prepared: &PreparedRequest) -> (String, String) {
    let PreparedRequest::Compatible(binding) = prepared else {
        panic!("a compatible request");
    };
    let (PreparedKind::Chat(http_call)
    | PreparedKind::Stream(http_call)
    | PreparedKind::Embedding(http_call)) = binding.inner.kind()
    else {
        panic!("an HTTP request");
    };
    let authorization = http_call
        .http
        .headers
        .get(AUTHORIZATION)
        .map(|value| value.to_str().expect("a text header").to_owned())
        .unwrap_or_default();
    (http_call.http.url.to_string(), authorization)
}

// the URL and Authorization header one call prepares after Compatible's credential stage
async fn sent(
    provider: ProviderId,
    request: &OperationRequest,
    mut call: Deployment,
) -> Result<(String, String), OperationError> {
    let prepared = Provider::Compatible(Compatible { provider })
        .prepare_with_secrets(request, &mut call, &catalog())
        .await?;
    Ok(url_and_authorization(&prepared))
}

#[tokio::test]
async fn live_gdc_sends_the_manager_key_over_the_map_one() {
    let reader = manager(&[("GDC_API_KEY", "vault-gdc")]);
    let environment = BTreeMap::from([(String::from("GDC_API_KEY"), String::from("map-gdc"))]);
    let hosted_keys = Some(vec![String::from("GDC_API_KEY")]);
    let runtime = live_runtime(&config(GDC_MODEL), &reader, hosted_keys, environment);
    let mut call = entry("gemini", None, &runtime);
    call.api_base = String::from(GDC_BASE);

    let (url, authorization) = sent(ProviderId::Gdc, &chat("gemini"), call)
        .await
        .expect("the gdc call");

    assert_eq!(authorization, "Bearer vault-gdc");
    assert!(url.starts_with(GDC_BASE), "{url}");
    assert_eq!(asked(&reader), ["GDC_API_KEY"]);
}

// _complete_gdc's `or` stops at litellm.gdc_key, and a passed base ends the base chain before GDC_API_BASE
#[tokio::test]
async fn live_gdc_its_own_key_leaves_the_variable_unasked() {
    let reader = manager(&[("GDC_API_KEY", "vault-gdc")]);
    let source = format!("{GDC_MODEL}litellm_settings:\n  gdc_key: sk-gdc\n");
    let runtime = live_runtime(&config(&source), &reader, None, BTreeMap::new());
    let mut call = entry("gemini", None, &runtime);
    call.api_base = String::from(GDC_BASE);

    let (_, authorization) = sent(ProviderId::Gdc, &chat("gemini"), call)
        .await
        .expect("the gdc call");

    assert_eq!(authorization, "Bearer sk-gdc");
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_gdc_a_base_only_in_the_map_is_used_and_not_asked() {
    let reader = manager(&[
        ("GDC_API_KEY", "vault-gdc"),
        ("GDC_API_BASE", "http://vault.example"),
    ]);
    let environment = BTreeMap::from([(
        String::from("GDC_API_BASE"),
        String::from("http://map.example"),
    )]);
    let hosted_keys = Some(vec![String::from("GDC_API_KEY")]);
    let runtime = live_runtime(&config(GDC_MODEL), &reader, hosted_keys, environment);

    let (url, _) = sent(
        ProviderId::Gdc,
        &chat("gemini"),
        entry("gemini", None, &runtime),
    )
    .await
    .expect("the gdc call");

    assert!(url.starts_with("http://map.example/"), "{url}");
    assert_eq!(asked(&reader), ["GDC_API_KEY"]);
}

// _complete_bytez reads litellm.bytez_key before BYTEZ_API_KEY and reads no base at all
#[tokio::test]
async fn live_bytez_its_own_key_leaves_the_variable_unasked() {
    let reader = manager(&[("BYTEZ_API_KEY", "vault-bytez")]);
    let source = "litellm_settings:\n  bytez_key: sk-bytez\n";
    let runtime = live_runtime(&config(source), &reader, None, BTreeMap::new());

    let (_, authorization) = sent(
        ProviderId::Bytez,
        &chat("org/model"),
        entry("org/model", None, &runtime),
    )
    .await
    .expect("the bytez call");

    assert_eq!(authorization, "Key sk-bytez");
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_bytez_reads_the_variable_when_no_key_is_set() {
    let reader = manager(&[("BYTEZ_API_KEY", "vault-bytez")]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());

    let (_, authorization) = sent(
        ProviderId::Bytez,
        &chat("org/model"),
        entry("org/model", None, &runtime),
    )
    .await
    .expect("the bytez call");

    assert_eq!(authorization, "Key vault-bytez");
    assert_eq!(asked(&reader), ["BYTEZ_API_KEY"]);
}

#[tokio::test]
async fn live_cometapi_a_rotated_answer_reaches_the_second_call() {
    let reader = manager(&[("COMETAPI_KEY", "vault-one")]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());
    let request = chat("gpt-4o");

    let (url, first) = sent(
        ProviderId::Cometapi,
        &request,
        entry("gpt-4o", None, &runtime),
    )
    .await
    .expect("the first call");
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(String::from("COMETAPI_KEY"), String::from("vault-two"));
    let (_, second) = sent(
        ProviderId::Cometapi,
        &request,
        entry("gpt-4o", None, &runtime),
    )
    .await
    .expect("the second call");

    assert_eq!(first, "Bearer vault-one");
    assert_eq!(second, "Bearer vault-two");
    assert!(url.starts_with(COMETAPI_BASE), "{url}");
}

// the CometAPI base chain reads litellm.api_base before COMETAPI_API_BASE, so the variable is never asked for
#[tokio::test]
async fn live_cometapi_the_litellm_base_leaves_the_base_variable_unasked() {
    let reader = manager(&[("COMETAPI_API_BASE", "http://vault.example/v1")]);
    let source = "litellm_settings:\n  api_base: https://global.example/v1\n";
    let runtime = live_runtime(&config(source), &reader, None, BTreeMap::new());

    let (url, _) = sent(
        ProviderId::Cometapi,
        &chat("gpt-4o"),
        entry("gpt-4o", Some("sk-deployment"), &runtime),
    )
    .await
    .expect("the cometapi call");

    assert!(url.starts_with("https://global.example/v1/"), "{url}");
    assert!(asked(&reader).is_empty());
}

// Python's `or` skips an empty passed key, so the chain goes on to COMETAPI_KEY
#[tokio::test]
async fn live_cometapi_an_empty_passed_key_falls_through_to_the_variable() {
    let reader = manager(&[("COMETAPI_KEY", "vault-comet")]);
    let hosted_keys = Some(vec![String::from("COMETAPI_KEY")]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, hosted_keys, BTreeMap::new());

    let (_, authorization) = sent(
        ProviderId::Cometapi,
        &chat("gpt-4o"),
        entry("gpt-4o", Some(""), &runtime),
    )
    .await
    .expect("the cometapi call");

    assert_eq!(authorization, "Bearer vault-comet");
    assert_eq!(asked(&reader), ["COMETAPI_KEY"]);
}

#[tokio::test]
async fn live_cometapi_embedding_sends_the_manager_key_over_the_map_one() {
    let reader = manager(&[("COMETAPI_KEY", "vault-comet")]);
    let environment = BTreeMap::from([(String::from("COMETAPI_KEY"), String::from("map-comet"))]);
    let hosted_keys = Some(vec![String::from("COMETAPI_KEY")]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, hosted_keys, environment);

    let (url, authorization) = sent(
        ProviderId::Cometapi,
        &embedding("text-embedding-3-small"),
        entry("text-embedding-3-small", None, &runtime),
    )
    .await
    .expect("the cometapi embedding");

    assert_eq!(authorization, "Bearer vault-comet");
    assert_eq!(url, "https://api.cometapi.com/v1/embeddings");
    assert_eq!(asked(&reader), ["COMETAPI_KEY"]);
}

// _complete_compactifai reads COMPACTIFAI_API_KEY before litellm.api_key and keeps the public base
#[tokio::test]
async fn live_compactifai_the_variable_beats_the_litellm_key() {
    let reader = manager(&[("COMPACTIFAI_API_KEY", "vault-compactifai")]);
    let source = "litellm_settings:\n  api_key: sk-global\n";
    let runtime = live_runtime(&config(source), &reader, None, BTreeMap::new());

    let (url, authorization) = sent(
        ProviderId::Compactifai,
        &chat("gpt-4o"),
        entry("gpt-4o", None, &runtime),
    )
    .await
    .expect("the compactifai call");

    assert_eq!(authorization, "Bearer vault-compactifai");
    assert!(url.starts_with("https://api.compactif.ai/v1/"), "{url}");
    assert_eq!(asked(&reader), ["COMPACTIFAI_API_KEY"]);
}

#[tokio::test]
async fn live_cometapi_a_key_written_into_the_map_after_the_build_reaches_the_next_call() {
    let reader = manager(&[]);
    let runtime = live_runtime(
        &config(NO_SETTINGS),
        &reader,
        Some(Vec::new()),
        BTreeMap::new(),
    );
    let request = chat("gpt-4o");
    let before = sent(
        ProviderId::Cometapi,
        &request,
        entry("gpt-4o", None, &runtime),
    )
    .await;

    runtime
        .secrets
        .environment
        .lock()
        .await
        .insert(String::from("COMETAPI_KEY"), String::from("map-comet"));
    let (_, after) = sent(
        ProviderId::Cometapi,
        &request,
        entry("gpt-4o", None, &runtime),
    )
    .await
    .expect("the call after the write");

    assert!(matches!(before, Err(OperationError::MissingApiKey)));
    assert_eq!(after, "Bearer map-comet");
    assert!(asked(&reader).is_empty());
}

// a deployment that names its own key and base ends both chains at their first link
#[rstest]
#[case::cometapi(ProviderId::Cometapi, "https://comet.example/v1")]
#[case::compactifai(ProviderId::Compactifai, "https://compact.example/v1")]
#[tokio::test]
async fn live_a_named_key_and_base_ask_for_nothing(
    #[case] provider: ProviderId,
    #[case] base: &str,
) {
    let reader = manager(&[]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());
    let mut call = entry("gpt-4o", Some("sk-deployment"), &runtime);
    call.api_base = String::from(base);

    let (url, authorization) = sent(provider, &chat("gpt-4o"), call)
        .await
        .expect("the call");

    assert_eq!(authorization, "Bearer sk-deployment");
    assert!(url.starts_with(base), "{url}");
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_deepseek_asks_the_reader_for_nothing() {
    let reader = manager(&[("DEEPSEEK_API_KEY", "vault-deepseek")]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());

    let (_, authorization) = sent(
        ProviderId::Deepseek,
        &chat("deepseek-chat"),
        entry("deepseek-chat", Some("sk-deployment"), &runtime),
    )
    .await
    .expect("the deepseek call");

    assert_eq!(authorization, "Bearer sk-deployment");
    assert!(asked(&reader).is_empty());
}

#[test]
fn prepare_without_stage_sends_a_cometapi_chat_to_the_public_base() {
    let params = r#"{"model":"gpt-4o","api_key":"sk-plain"}"#;
    let mut call = Deployment::from_params(serde_json::from_str(params).expect("the params"))
        .expect("the deployment");
    call.api_base.clear();

    let prepared = Compatible {
        provider: ProviderId::Cometapi,
    }
    .prepare(&chat("gpt-4o"), &call, &catalog())
    .expect("the cometapi call");
    let (url, authorization) = url_and_authorization(&prepared);

    assert_eq!(url, "https://api.cometapi.com/v1/chat/completions");
    assert_eq!(authorization, "Bearer sk-plain");
}

// from_params gives a deployment without a base the OpenAI one, which the CometAPI chain reads as unset
#[tokio::test]
async fn live_cometapi_the_openai_default_base_reaches_the_base_variable() {
    let reader = manager(&[("COMETAPI_API_BASE", "http://vault.example/v1")]);
    let runtime = live_runtime(&config(NO_SETTINGS), &reader, None, BTreeMap::new());
    let mut call = entry("gpt-4o", Some("sk-deployment"), &runtime);
    call.api_base = String::from("https://api.openai.com/v1");

    let (url, _) = sent(ProviderId::Cometapi, &chat("gpt-4o"), call)
        .await
        .expect("the cometapi call");

    assert!(url.starts_with("http://vault.example/v1/"), "{url}");
    assert_eq!(asked(&reader), ["COMETAPI_API_BASE"]);
}
