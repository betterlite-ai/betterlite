#![cfg(test)]

use super::{
    ChatOperation, ChatRequest, ControlOptions, Deployment, OperationError, OperationRequest,
    PreparedHttp, PreparedRequest, SelfHostedRuntime, SubscriptionRuntime, XaiMistral,
    XaiMistralPrepared, XaiMistralRequest, catalog, environment_secrets, listed,
    shared_environment, target,
};
use crate::azure_dispatch::call_environment::PrepareWithSecrets as _;
use crate::compatible_providers::tests::live_credentials::{config, embedding, entry};
use crate::provider::Provider;
use crate::provider::credentials::Purpose;
use crate::regional_host_dispatch::gateway::tests::live_gigachat::{
    asked, live_runtime as regional, manager,
};
use http::header::AUTHORIZATION;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use std::collections::BTreeMap;
use std::sync::Arc;

const XAI: &str = "xai/grok";
const CODESTRAL: &str = "codestral/latest";

pub(super) fn chat(model: &str) -> Box<ChatOperation> {
    let request =
        ChatRequest::parse(br#"{"messages":[{"role":"user","content":"hello"}]}"#).unwrap();
    Box::new(ChatOperation {
        model: model.to_owned(),
        request,
        control: ControlOptions::default(),
    })
}

pub(super) async fn prepare(
    deployment: &mut Deployment,
    request: &OperationRequest,
) -> Result<PreparedHttp, OperationError> {
    let prepared = Provider::XaiMistral(XaiMistral)
        .prepare_with_secrets(request, deployment, &catalog())
        .await?;
    let PreparedRequest::XaiMistral(XaiMistralPrepared::Http(plan)) = prepared else {
        panic!("expected an HTTP call")
    };
    Ok(plan.chat.http)
}

#[tokio::test]
async fn live_xai_rotates_and_uses_the_unhosted_map_base() {
    let reader = manager(&[("XAI_API_KEY", "first")]);
    let map = BTreeMap::from([
        (
            "XAI_API_BASE".to_owned(),
            "https://live.example/v1/".to_owned(),
        ),
        ("XAI_API_KEY".to_owned(), "stale".to_owned()),
    ]);
    let runtime = regional(
        &config("{}"),
        &reader,
        Some(vec!["XAI_API_KEY".to_owned()]),
        map,
    );
    let mut call = entry(XAI, None, &runtime);
    let first = prepare(&mut call, &OperationRequest::Chat(chat(XAI)))
        .await
        .unwrap();
    assert_eq!(first.headers[AUTHORIZATION], "Bearer first");
    assert_eq!(
        first.url.as_str(),
        "https://live.example/v1/chat/completions"
    );
    assert_eq!(call.endpoint, first.url);
    reader
        .answers
        .lock()
        .unwrap()
        .insert("XAI_API_KEY".to_owned(), "second".to_owned());
    let mut next = entry(XAI, None, &runtime);
    let second = prepare(&mut next, &OperationRequest::Chat(chat(XAI)))
        .await
        .unwrap();
    assert_eq!(second.headers[AUTHORIZATION], "Bearer second");
    assert_eq!(asked(&reader), ["XAI_API_KEY", "XAI_API_KEY"]);
}

#[rstest]
#[case::loaded("litellm_settings: {xai_key: loaded, api_key: generic}", "Bearer loaded", &["XAI_API_BASE"])]
#[case::generic("litellm_settings: {api_key: generic}", "Bearer live", &["XAI_API_BASE", "XAI_API_KEY"])]
#[tokio::test]
async fn live_xai_stream_uses_only_the_provider_setting(
    #[case] source: &str,
    #[case] expected: &str,
    #[case] reads: &[&str],
) {
    let settings = config(source);
    let reader = manager(&[
        ("XAI_API_KEY", "live"),
        ("XAI_API_BASE", "https://host.example"),
    ]);
    let runtime = regional(&settings, &reader, None, BTreeMap::new());
    let (_, client, _) = shared_environment(BTreeMap::new());
    let mut call = entry(XAI, None, &runtime);
    call.subscription = Some(Arc::new(SubscriptionRuntime::new(
        &settings,
        &client,
        Arc::default(),
    )));
    let sent = prepare(&mut call, &OperationRequest::Stream(chat(XAI)))
        .await
        .unwrap();
    assert_eq!(sent.headers[AUTHORIZATION], expected);
    assert_eq!(sent.url.as_str(), "https://host.example/chat/completions");
    assert_eq!(asked(&reader), reads);
}

#[tokio::test]
async fn live_codestral_reads_the_base_before_the_key() {
    let reader = manager(&[
        ("CODESTRAL_API_KEY", "held"),
        ("CODESTRAL_API_BASE", "https://code.example/v1"),
    ]);
    let runtime = regional(&config("{}"), &reader, None, BTreeMap::new());
    let mut call = entry(CODESTRAL, None, &runtime);
    let sent = prepare(&mut call, &OperationRequest::Chat(chat(CODESTRAL)))
        .await
        .unwrap();
    assert_eq!(sent.headers[AUTHORIZATION], "Bearer held");
    assert_eq!(
        sent.url.as_str(),
        "https://code.example/v1/chat/completions"
    );
    assert_eq!(call.endpoint, sent.url);
    assert_eq!(asked(&reader), ["CODESTRAL_API_BASE", "CODESTRAL_API_KEY"]);
}

#[tokio::test]
async fn live_codestral_boolean_base_fails_before_the_key() {
    let reader = manager(&[
        ("CODESTRAL_API_BASE", "True"),
        ("CODESTRAL_API_KEY", "private"),
    ]);
    let runtime = regional(&config("{}"), &reader, None, BTreeMap::new());
    let mut call = entry(CODESTRAL, None, &runtime);
    assert_bad_base(&mut call).await;
    assert_eq!(asked(&reader), ["CODESTRAL_API_BASE"]);
    let mut local = entry(
        CODESTRAL,
        None,
        &regional(&config("{}"), &reader, None, BTreeMap::new()),
    );
    let map = BTreeMap::from([("CODESTRAL_API_BASE".to_owned(), "true".to_owned())]);
    Arc::get_mut(local.regional.as_mut().unwrap())
        .unwrap()
        .secrets = environment_secrets(map);
    assert_bad_base(&mut local).await;
}

async fn assert_bad_base(call: &mut Deployment) {
    let Err(OperationError::Provider { response }) =
        prepare(call, &OperationRequest::Chat(chat(CODESTRAL))).await
    else {
        panic!("expected a secret read failure")
    };
    assert_eq!(response.status, 500);
    assert_eq!(
        response.body,
        b"CODESTRAL_API_BASE holds a boolean where a text value belongs"
    );
}

#[rstest]
#[case::xai(XAI)]
#[case::codestral(CODESTRAL)]
#[case::mistral("mistral/m")]
#[tokio::test]
async fn live_explicit_key_and_base_skip_the_manager(#[case] model: &str) {
    let reader = manager(&[]);
    let mut call = listed(model);
    call.regional = Some(regional(&config("{}"), &reader, None, BTreeMap::new()));
    let sent = prepare(&mut call, &OperationRequest::Chat(chat(model)))
        .await
        .unwrap();
    assert_eq!(sent.headers[AUTHORIZATION], "Bearer secret");
    assert_eq!(sent.url.as_str(), "https://example.com/v1/chat/completions");
    assert!(asked(&reader).is_empty());
}

#[rstest]
#[case::xai(XAI, "XAI_API_BASE", "XAI_API_KEY", "https://api.x.ai/v1")]
#[case::codestral(
    CODESTRAL,
    "CODESTRAL_API_BASE",
    "CODESTRAL_API_KEY",
    "https://codestral.mistral.ai/v1"
)]
#[tokio::test]
async fn live_empty_answers_ignore_startup_values(
    #[case] model: &str,
    #[case] base: &str,
    #[case] key: &str,
    #[case] default_base: &str,
) {
    let reader = manager(&[(base, ""), (key, "False")]);
    let stale = BTreeMap::from([
        (base.to_owned(), "https://old.example".to_owned()),
        (key.to_owned(), "old".to_owned()),
    ]);
    let (settings, client, models) = shared_environment(stale.clone());
    let startup = SelfHostedRuntime::new(&settings, stale, &client, &models).unwrap();
    let runtime = regional(&settings, &reader, None, BTreeMap::new());
    let mut call = entry(model, None, &runtime);
    call.self_hosted = Some(Arc::new(startup));
    call.subscription = Some(Arc::new(SubscriptionRuntime::new(
        &settings,
        &client,
        Arc::default(),
    )));
    let sent = prepare(&mut call, &OperationRequest::Chat(chat(model)))
        .await
        .unwrap();
    assert!(!sent.headers.contains_key(AUTHORIZATION));
    assert_eq!(call.api_base, default_base);
    assert_eq!(
        call.endpoint.as_str(),
        format!("{default_base}/chat/completions")
    );
    assert_eq!(asked(&reader), [base, key]);
}

#[tokio::test]
async fn live_embedding_resolves_credentials_before_prepare() {
    let reader = manager(&[("XAI_API_KEY", "held")]);
    let runtime = regional(&config("{}"), &reader, None, BTreeMap::new());
    let mut call = entry(XAI, None, &runtime);
    let result = Provider::XaiMistral(XaiMistral)
        .prepare_with_secrets(&embedding(XAI), &mut call, &catalog())
        .await;
    assert!(matches!(
        result,
        Err(OperationError::UnavailableAdapter { .. })
    ));
    assert_eq!(call.api_key.unwrap().expose_secret(), "held");
    assert_eq!(asked(&reader), ["XAI_API_BASE", "XAI_API_KEY"]);
}

#[tokio::test]
async fn live_model_discovery_skips_chat_credentials() {
    let reader = manager(&[]);
    let runtime = regional(&config("{}"), &reader, None, BTreeMap::new());
    let mut call = entry(XAI, Some("explicit"), &runtime);
    let sent = prepare(
        &mut call,
        &OperationRequest::XaiMistral(XaiMistralRequest::Models),
    )
    .await
    .unwrap();
    assert_eq!(sent.url.as_str(), "https://api.x.ai/v1/models");
    assert!(asked(&reader).is_empty());
}

#[tokio::test]
async fn live_codestral_invalid_manager_text_names_the_base_only() {
    // The manager treats lowercase true as text, while the environment treats it as a boolean.
    let reader = manager(&[
        ("CODESTRAL_API_BASE", "true"),
        ("CODESTRAL_API_KEY", "private"),
    ]);
    let runtime = regional(&config("{}"), &reader, None, BTreeMap::new());
    let mut call = entry(CODESTRAL, None, &runtime);
    let Err(OperationError::Provider { response }) =
        prepare(&mut call, &OperationRequest::Chat(chat(CODESTRAL))).await
    else {
        panic!("expected an invalid base")
    };
    assert_eq!(response.status, 500);
    assert_eq!(response.body, b"CODESTRAL_API_BASE is not a valid URL");
}

#[rstest]
#[case::xai(XAI, "https://api.x.ai/v1/chat/completions", None)]
#[case::codestral(CODESTRAL, "https://codestral.mistral.ai/v1/chat/completions", None)]
#[case::mistral("mistral/m", "https://api.mistral.ai/v1/chat/completions", None)]
#[tokio::test]
async fn live_without_regional_runtime_ignores_startup_values(
    #[case] model: &str,
    #[case] expected: &str,
    #[case] bearer: Option<&str>,
) {
    let (slug, _) = model.split_once('/').unwrap();
    let prefix = slug.to_ascii_uppercase();
    let map = BTreeMap::from([
        (
            format!("{prefix}_API_BASE"),
            "https://old.example".to_owned(),
        ),
        (format!("{prefix}_API_KEY"), "old".to_owned()),
    ]);
    let (settings, client, models) = shared_environment(map.clone());
    let startup = SelfHostedRuntime::new(&settings, map, &client, &models).unwrap();
    let mut call = listed(model);
    call.self_hosted = Some(Arc::new(startup));
    call.api_key = None;
    call.api_base.clear();
    let sent = prepare(&mut call, &OperationRequest::Chat(chat(model)))
        .await
        .unwrap();
    assert_eq!(sent.url.as_str(), expected);
    assert_eq!(
        sent.headers
            .get(AUTHORIZATION)
            .map(|value| value.to_str().unwrap()),
        bearer
    );
}

#[tokio::test]
async fn live_xai_uses_account_key_only() {
    let (mut settings, client, _) = shared_environment(BTreeMap::from([(
        "XAI_API_BASE".to_owned(),
        "https://old.example".to_owned(),
    )]));
    settings.sections.xai_identity.xai_key = Some(SecretString::from("configured"));
    let mut deployment = listed("xai/grok");
    deployment.subscription = Some(Arc::new(SubscriptionRuntime::new(
        &settings,
        &client,
        Arc::default(),
    )));
    deployment.api_key = None;
    deployment.api_base.clear();
    let secrets = environment_secrets(BTreeMap::from([(
        "XAI_API_KEY".to_owned(),
        "live".to_owned(),
    )]));
    let resolved = target::resolve_live(&deployment, target::Arm::Xai, Purpose::Chat, &secrets)
        .await
        .unwrap();
    assert_eq!(resolved.api_key.unwrap().expose_secret(), "configured");
    assert_eq!(resolved.api_base.as_deref(), Some("https://api.x.ai/v1"));
}
