use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use betterlite_config::loader::ConfigLoader;
use betterlite_config::types::Config;
use betterlite_openai::embedding::EmbeddingRequest;
use http::header::AUTHORIZATION;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::operation::{EmbeddingOperation, OperationError, OperationRequest};
use crate::prepared::PreparedRequest;
use crate::prepared::deployment::Deployment;
use crate::provider::Provider;

use super::super::runtime::RegionalRuntime;
use super::super::{Call, Regional};
use super::catalog;
use super::live_gigachat::{asked, live_runtime, manager};
use super::regional_calls::{CHAT, chat_request, regional_entry};

const NO_SETTINGS: &str = "model_list: []\n";
const MINIMAX: &str = "MiniMax-M2";
const MINIMAX_BASE: &str = "https://api.minimax.io/v1/";

fn settings(source: &str) -> Config {
    ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load(source)
    .expect("the config")
}

// a call's own deployment with an empty base, so the chains reach their variables
fn entry(model: &str, api_key: Option<&str>, runtime: &Arc<RegionalRuntime>) -> Deployment {
    let mut entry = regional_entry(model, "", Arc::clone(runtime));
    entry.api_key = api_key.map(SecretString::from);
    entry
}

// the URL and Authorization header a MiniMax or NLP Cloud chat prepares after its credential stage
async fn sent_chat(
    regional: Regional,
    mut entry: Deployment,
) -> Result<(String, String), OperationError> {
    let prepared = Provider::Regional(regional)
        .prepare_with_secrets(&chat_request(CHAT, false), &mut entry, &catalog())
        .await?;
    let PreparedRequest::Regional(sent) = prepared else {
        panic!("a regional request");
    };
    let chat = match &sent.call {
        Call::Minimax(chat) => chat.as_ref(),
        Call::NlpCloud(call) => &call.chat,
        Call::Gigachat(_) | Call::Compatible(_) | Call::Embedding(_) => {
            panic!("a MiniMax or NLP Cloud chat")
        }
    };
    let authorization = chat
        .http
        .headers
        .get(AUTHORIZATION)
        .map(|value| value.to_str().expect("a text header").to_owned())
        .unwrap_or_default();
    Ok((chat.http.url.to_string(), authorization))
}

// the key an embedding arm hands its port after the credential stage
async fn sent_key(regional: Regional, mut entry: Deployment) -> Option<String> {
    let request = OperationRequest::Embedding(Box::new(EmbeddingOperation {
        model: String::from("emb"),
        request: serde_json::from_str::<EmbeddingRequest>(r#"{"model":"client","input":"hi"}"#)
            .expect("an embedding request"),
    }));
    let prepared = Provider::Regional(regional)
        .prepare_with_secrets(&request, &mut entry, &catalog())
        .await
        .expect("the embedding call");
    let PreparedRequest::Regional(sent) = prepared else {
        panic!("a regional request");
    };
    let Call::Embedding(call) = &sent.call else {
        panic!("an embedding call");
    };
    call.call
        .api_key
        .as_ref()
        .map(|key| key.expose_secret().to_owned())
}

#[tokio::test]
async fn live_minimax_sends_the_manager_key_over_the_map_one() {
    let reader = manager(&[("MINIMAX_API_KEY", "vault-minimax")]);
    let environment =
        BTreeMap::from([(String::from("MINIMAX_API_KEY"), String::from("map-minimax"))]);
    let hosted_keys = Some(vec![String::from("MINIMAX_API_KEY")]);
    let runtime = live_runtime(&settings(NO_SETTINGS), &reader, hosted_keys, environment);

    let (url, authorization) = sent_chat(Regional::Minimax, entry(MINIMAX, None, &runtime))
        .await
        .expect("the minimax call");

    assert_eq!(authorization, "Bearer vault-minimax");
    assert!(url.starts_with(MINIMAX_BASE), "{url}");
    assert_eq!(asked(&reader), ["MINIMAX_API_KEY"]);
}

#[tokio::test]
async fn live_minimax_a_changed_answer_reaches_the_next_call() {
    let reader = manager(&[("MINIMAX_API_KEY", "vault-one")]);
    let hosted_keys = Some(vec![String::from("MINIMAX_API_KEY")]);
    let runtime = live_runtime(
        &settings(NO_SETTINGS),
        &reader,
        hosted_keys,
        BTreeMap::new(),
    );

    let (_, first) = sent_chat(Regional::Minimax, entry(MINIMAX, None, &runtime))
        .await
        .expect("the first call");
    reader
        .answers
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(String::from("MINIMAX_API_KEY"), String::from("vault-two"));
    let (_, second) = sent_chat(Regional::Minimax, entry(MINIMAX, None, &runtime))
        .await
        .expect("the second call");

    assert_eq!(first, "Bearer vault-one");
    assert_eq!(second, "Bearer vault-two");
}

// MINIMAX_API_BASE sits outside hosted_keys, so get_secret_str reads it from the live map and never asks the manager
#[tokio::test]
async fn live_minimax_a_base_only_in_the_map_is_used_and_not_asked() {
    let reader = manager(&[
        ("MINIMAX_API_KEY", "vault-minimax"),
        ("MINIMAX_API_BASE", "http://vault.example/v1"),
    ]);
    let environment = BTreeMap::from([(
        String::from("MINIMAX_API_BASE"),
        String::from("http://map.example/v1"),
    )]);
    let hosted_keys = Some(vec![String::from("MINIMAX_API_KEY")]);
    let runtime = live_runtime(&settings(NO_SETTINGS), &reader, hosted_keys, environment);

    let (url, _) = sent_chat(Regional::Minimax, entry(MINIMAX, None, &runtime))
        .await
        .expect("the minimax call");

    assert!(url.starts_with("http://map.example/v1/"), "{url}");
    assert_eq!(asked(&reader), ["MINIMAX_API_KEY"]);
}

#[tokio::test]
async fn live_minimax_a_passed_key_leaves_the_variable_unasked() {
    let reader = manager(&[("MINIMAX_API_KEY", "vault-minimax")]);
    let hosted_keys = Some(vec![String::from("MINIMAX_API_KEY")]);
    let runtime = live_runtime(
        &settings(NO_SETTINGS),
        &reader,
        hosted_keys,
        BTreeMap::new(),
    );

    let (_, authorization) = sent_chat(
        Regional::Minimax,
        entry(MINIMAX, Some("sk-deployment"), &runtime),
    )
    .await
    .expect("the minimax call");

    assert_eq!(authorization, "Bearer sk-deployment");
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_minimax_a_key_written_into_the_map_after_the_build_reaches_the_next_call() {
    let reader = manager(&[]);
    let runtime = live_runtime(
        &settings(NO_SETTINGS),
        &reader,
        Some(Vec::new()),
        BTreeMap::new(),
    );

    let (_, before) = sent_chat(Regional::Minimax, entry(MINIMAX, None, &runtime))
        .await
        .expect("the call before the write");
    runtime
        .secrets
        .environment
        .lock()
        .await
        .insert(String::from("MINIMAX_API_KEY"), String::from("map-minimax"));
    let (_, after) = sent_chat(Regional::Minimax, entry(MINIMAX, None, &runtime))
        .await
        .expect("the call after the write");

    assert_eq!(before, "");
    assert_eq!(after, "Bearer map-minimax");
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_nlp_cloud_its_own_key_leaves_the_variable_unasked() {
    let reader = manager(&[("NLP_CLOUD_API_KEY", "vault-nlp")]);
    let source = "litellm_settings:\n  nlp_cloud_key: sk-section\n";
    let hosted_keys = Some(vec![String::from("NLP_CLOUD_API_KEY")]);
    let runtime = live_runtime(&settings(source), &reader, hosted_keys, BTreeMap::new());

    let (_, authorization) = sent_chat(Regional::NlpCloud, entry("chatdolphin", None, &runtime))
        .await
        .expect("the nlp cloud call");

    assert_eq!(authorization, "Token sk-section");
    assert!(asked(&reader).is_empty());
}

// The manager parses Python literals, while the environment alone accepts lowercase booleans.
#[rstest]
#[case::manager(true)]
#[case::environment(false)]
#[tokio::test]
async fn live_nlp_cloud_a_boolean_key_fails_naming_the_variable(#[case] managed: bool) {
    let reader = manager(&[("NLP_CLOUD_API_KEY", "True")]);
    let environment = BTreeMap::from([(String::from("NLP_CLOUD_API_KEY"), String::from("true"))]);
    let runtime = live_runtime(&settings(NO_SETTINGS), &reader, None, environment);
    if !managed {
        *runtime.secrets.lookup.manager.write().unwrap() = None;
    }

    let outcome = sent_chat(Regional::NlpCloud, entry("chatdolphin", None, &runtime)).await;

    let Err(OperationError::Provider { response }) = outcome else {
        panic!("a read failure");
    };
    assert_eq!(response.status, 500);
    let body = String::from_utf8(response.body).expect("a text body");
    assert!(body.contains("NLP_CLOUD_API_KEY"), "{body}");
    assert!(!body.to_lowercase().contains("true"));
    assert_eq!(asked(&reader).len(), usize::from(managed));
}

// get_llm_provider's VOLCENGINE_API_KEY comes before litellm.api_key and the arm's ARK_API_KEY
#[rstest]
#[case::volcengine_answered(
    &[("VOLCENGINE_API_KEY", "vault-volcengine"), ("ARK_API_KEY", "vault-ark")],
    "vault-volcengine",
    &["VOLCENGINE_API_KEY"]
)]
#[case::only_ark_answered(
    &[("ARK_API_KEY", "vault-ark")],
    "vault-ark",
    &["VOLCENGINE_API_KEY", "ARK_API_KEY"]
)]
#[tokio::test]
async fn live_volcengine_reads_ark_only_after_its_own_variable(
    #[case] answers: &[(&str, &str)],
    #[case] expected: &str,
    #[case] names: &[&str],
) {
    let reader = manager(answers);
    let runtime = live_runtime(&settings(NO_SETTINGS), &reader, None, BTreeMap::new());

    let key = sent_key(Regional::Volcengine, entry("ep-volc", None, &runtime)).await;

    assert_eq!(key.as_deref(), Some(expected));
    assert_eq!(asked(&reader), names);
}

// resolve_dashscope_family_api_key asks the brand's own name before DASHSCOPE_API_KEY, and DashScope has none of its own
#[rstest]
#[case::qwencloud(Regional::Qwencloud, &["QWENCLOUD_API_KEY", "DASHSCOPE_API_KEY"])]
#[case::platform(Regional::QwenAiPlatform, &["QWEN_AI_PLATFORM_API_KEY", "DASHSCOPE_API_KEY"])]
#[case::dashscope(Regional::Dashscope, &["DASHSCOPE_API_KEY"])]
#[tokio::test]
async fn live_dashscope_family_asks_its_names_in_order(
    #[case] regional: Regional,
    #[case] names: &[&str],
) {
    let reader = manager(&[("DASHSCOPE_API_KEY", "vault-dashscope")]);
    let runtime = live_runtime(&settings(NO_SETTINGS), &reader, None, BTreeMap::new());

    let key = sent_key(regional, entry("text-embedding-v4", None, &runtime)).await;

    assert_eq!(key.as_deref(), Some("vault-dashscope"));
    assert_eq!(asked(&reader), names);
}
