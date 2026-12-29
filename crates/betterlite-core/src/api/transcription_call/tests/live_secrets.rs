#![cfg(test)]

use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::resolution::ProviderIdentity;
use betterlite_openai::api::audio_file_input::AudioFile;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use std::sync::Arc;

use super::support::request_for;
use super::{
    Harness, Snapshot, TargetKind, header_map, params, response, runtime, secret, value, wav,
};
use crate::api::resource_sdk_settings::live_chains::LiveChainError;
use crate::api::resource_sdk_settings::live_chains::fixtures::{
    answer, environment_only, reads, recording,
};
use crate::api::transcription_call::call::{SuppliedClientKind, TranscriptionCall};
use crate::api::transcription_call::error::{AsyncTranscriptionError, TranscriptionError};
use crate::api::transcription_call::plan::openai_credentials;
use betterlite_error::error::ErrorClass;

const KEY: &str = "OPENAI_API_KEY";
const ORG: &str = "OPENAI_ORGANIZATION";
const AZURE_KEY: &str = "AZURE_API_KEY";
const TOKEN: &str = "AZURE_AD_TOKEN";

#[test]
fn transcription_credential_precedence() {
    runtime().block_on(async {
        let mut harness = Harness::new();
        harness.settings.api_base = Some(String::from("https://global.test/v1"));
        harness.settings.api_key = Some(secret("global-key"));
        harness.settings.openai_key = Some(secret("openai-key"));
        harness.secrets = environment_only(&[
            (KEY, "env-key"),
            (ORG, "env-org"),
            ("OPENAI_BASE_URL", "https://env-base.test/v1"),
        ]);
        harness.settings.organization = Some(String::from("global-org"));
        let audio = wav(1);
        harness.dispatch.reply(response(r#"{"text":"Hello"}"#));
        let mut openai = request_for("openai/whisper-1");
        openai.api_base = Some(String::from("https://call.test/v1"));
        openai.api_key = Some(secret("call-key"));
        harness
            .service()
            .transcription(&openai, AudioFile::Bytes(&audio))
            .await
            .expect("the transcription succeeds");
        let call_base = harness.dispatch.last();
        assert_eq!(call_base.api_base.as_deref(), Some("https://call.test/v1"));
        assert_eq!(call_base.api_key.as_deref(), Some("call-key"));
        assert_eq!(call_base.organization.as_deref(), Some("global-org"));
        // a dynamic empty key replaces the call key, and the branch chain then skips it
        harness.dispatch.reply(response(r#"{"text":"Hello"}"#));
        let mut empty = request_for("openai/whisper-1");
        empty.api_key = Some(secret(""));
        harness
            .service()
            .transcription(&empty, AudioFile::Bytes(&audio))
            .await
            .expect("the transcription succeeds");
        let second = harness.dispatch.last();
        assert_eq!(second.api_key.as_deref(), Some("global-key"));
        assert_eq!(second.api_base.as_deref(), Some("https://global.test/v1"));
        // base_url stands in for a missing api_base
        harness.dispatch.reply(response(r#"{"text":"Hello"}"#));
        let mut from_base_url = request_for("openai/whisper-1");
        from_base_url.base_url = Some(String::from("https://base-url.test/v1"));
        harness
            .service()
            .transcription(&from_base_url, AudioFile::Bytes(&audio))
            .await
            .expect("the transcription succeeds");
        assert_eq!(
            harness.dispatch.last().api_base.as_deref(),
            Some("https://base-url.test/v1")
        );
        // the environment-key fallbacks come after the globals, and OPENAI_ORGANIZATION after litellm.organization
        harness.settings.api_key = None;
        harness.settings.openai_key = None;
        harness.settings.organization = Some(String::new());
        harness.settings.api_base = None;
        harness.dispatch.reply(response(r#"{"text":"Hello"}"#));
        let plain = request_for("openai/whisper-1");
        harness
            .service()
            .transcription(&plain, AudioFile::Bytes(&audio))
            .await
            .expect("the transcription succeeds");
        let env_choice = harness.dispatch.last();
        assert_eq!(env_choice.api_key.as_deref(), Some("env-key"));
        assert_eq!(
            env_choice.api_base.as_deref(),
            Some("https://env-base.test/v1")
        );
        assert_eq!(env_choice.organization.as_deref(), Some("env-org"));
        // azure: base, version, token and key each take their own call/global/env order
        let mut azure = Harness::new();
        azure.settings.api_base = Some(String::from("https://litellm-base.test"));
        azure.settings.api_version = Some(String::from("2023-09-01"));
        azure.settings.api_key = Some(secret("litellm-key"));
        azure.settings.azure_key = Some(secret("azure-key"));
        azure.secrets = environment_only(&[
            (AZURE_KEY, "env-azure-key"),
            ("AZURE_OPENAI_API_KEY", "env-azure-openai-key"),
            (TOKEN, "env-token"),
        ]);
        azure.dispatch.reply(response(r#"{"text":"Hello"}"#));
        let mut azure_call = request_for("azure/whisper");
        azure_call.api_version = Some(String::from("2024-06-01"));
        azure_call.azure_ad_token = Some(secret("call-token"));
        azure_call.extra_headers = Some(header_map(&[("x-caller", "yes")]));
        azure_call.params = params(r#"{"azure_ad_token":"call-token"}"#);
        azure
            .service()
            .transcription(&azure_call, AudioFile::Bytes(&audio))
            .await
            .expect("the azure transcription succeeds");
        let azure_target = azure.dispatch.last();
        assert_eq!(azure_target.kind, TargetKind::Azure);
        assert_eq!(
            azure_target.api_base.as_deref(),
            Some("https://litellm-base.test")
        );
        assert_eq!(azure_target.api_version.as_deref(), Some("2024-06-01"));
        assert_eq!(azure_target.api_key.as_deref(), Some("litellm-key"));
        assert_eq!(azure_target.azure_ad_token.as_deref(), Some("call-token"));
        assert_eq!(
            azure_target.optional_params.get("extra_headers"),
            Some(&value(r#"{"x-caller":"yes"}"#))
        );
        assert_eq!(
            azure_target.litellm_params.get("azure_ad_token"),
            Some(&value(r#""call-token""#))
        );
        // an empty call key falls through, and AZURE_OPENAI_API_KEY alone never fills this branch's key
        let mut env_only = Harness::new();
        env_only.secrets = environment_only(&[
            ("AZURE_OPENAI_API_KEY", "env-azure-openai-key"),
            (TOKEN, "env-token"),
        ]);
        env_only.dispatch.reply(response(r#"{"text":"Hello"}"#));
        let mut empty_key = request_for("azure/whisper");
        empty_key.api_key = Some(secret(""));
        env_only
            .service()
            .transcription(&empty_key, AudioFile::Bytes(&audio))
            .await
            .expect("the azure transcription succeeds");
        let env_target = env_only.dispatch.last();
        assert_eq!(env_target.api_key, None);
        assert_eq!(
            env_target.optional_params.get("extra_headers"),
            Some(&JsonValue::Null)
        );
        assert_eq!(env_target.azure_ad_token.as_deref(), Some("env-token"));
    });
}

fn managed(reader: &Arc<RecordingReader>) -> Harness {
    let mut harness = Harness::new();
    harness.secrets = live_with_reader(Arc::clone(reader), None, Arc::default());
    harness
}

async fn transcribe(harness: &Harness, call: &TranscriptionCall) -> Snapshot {
    harness.dispatch.reply(response(r#"{"text":"Hello"}"#));
    harness
        .service()
        .transcription(call, AudioFile::Bytes(&wav(1)))
        .await
        .unwrap();
    harness.dispatch.last()
}

#[tokio::test]
async fn live_azure_token_precedes_the_only_key() {
    let reader = recording(&[
        (TOKEN, "token"),
        (AZURE_KEY, "key"),
        ("AZURE_OPENAI_API_KEY", "ignored"),
    ]);
    let harness = managed(&reader);
    let mut call = request_for("azure/whisper");
    call.api_base = Some(String::from("https://azure.test"));
    call.api_version = Some(String::from("2024-06-01"));
    let first = transcribe(&harness, &call).await;
    assert_eq!(first.kind, TargetKind::Azure);
    assert_eq!(first.azure_ad_token.as_deref(), Some("token"));
    assert_eq!(first.api_key.as_deref(), Some("key"));
    assert_eq!(reads(&reader), [TOKEN, AZURE_KEY]);
    call.azure_ad_token = Some(secret("explicit"));
    answer(&reader, AZURE_KEY, "rotated");
    let second = transcribe(&harness, &call).await;
    assert_eq!(second.azure_ad_token.as_deref(), Some("explicit"));
    assert_eq!(second.api_key.as_deref(), Some("rotated"));
    assert_eq!(reads(&reader), [TOKEN, AZURE_KEY, AZURE_KEY]);
}

#[tokio::test]
async fn live_azure_base_and_version_are_read_first() {
    let reader = recording(&[
        ("AZURE_API_BASE", "https://live.test"),
        ("AZURE_API_VERSION", "2024-06-01"),
        (TOKEN, "True"),
        (AZURE_KEY, "True"),
    ]);
    let harness = managed(&reader);
    let target = transcribe(&harness, &request_for("azure/whisper")).await;
    assert_eq!(
        reads(&reader),
        ["AZURE_API_BASE", "AZURE_API_VERSION", TOKEN, AZURE_KEY]
    );
    assert_eq!(target.api_base.as_deref(), Some("https://live.test"));
    assert_eq!(target.api_version.as_deref(), Some("2024-06-01"));
    assert!(target.azure_ad_token.is_none());
    assert!(target.api_key.is_none());
}

#[tokio::test]
async fn live_azure_drops_boolean_environment_values() {
    let mut harness = Harness::new();
    harness.secrets = environment_only(&[
        ("AZURE_API_BASE", "true"),
        ("AZURE_API_VERSION", "true"),
        (TOKEN, "true"),
        (AZURE_KEY, "true"),
    ]);
    let target = transcribe(&harness, &request_for("azure/whisper")).await;
    assert!(target.api_base.is_none());
    assert!(target.api_version.is_none());
    assert!(target.api_key.is_none());
    assert!(target.azure_ad_token.is_none());
}

#[tokio::test]
async fn live_openai_organization_before_key() {
    let reader = recording(&[(ORG, "org"), (KEY, "first")]);
    let mut harness = managed(&reader);
    let mut call = request_for("openai/whisper-1");
    call.api_base = Some(String::from("https://whisper.test/v1"));
    let target = transcribe(&harness, &call).await;
    assert_eq!(target.organization.as_deref(), Some("org"));
    assert_eq!(target.api_key.as_deref(), Some("first"));
    assert_eq!(reads(&reader), [ORG, KEY]);
    harness.settings.organization = Some(String::from("global"));
    answer(&reader, KEY, "second");
    let second = transcribe(&harness, &call).await;
    assert_eq!(second.organization.as_deref(), Some("global"));
    assert_eq!(second.api_key.as_deref(), Some("second"));
    assert_eq!(reads(&reader), [ORG, KEY, KEY]);
}

#[tokio::test]
async fn live_openai_base_falls_through_in_order() {
    let reader = recording(&[("OPENAI_API_BASE", "https://live.test/v1")]);
    let harness = managed(&reader);
    let target = transcribe(&harness, &request_for("openai/whisper-1")).await;
    assert_eq!(
        reads(&reader),
        ["OPENAI_BASE_URL", "OPENAI_API_BASE", ORG, KEY]
    );
    assert_eq!(target.api_base.as_deref(), Some("https://live.test/v1"));
}

#[rstest]
#[case::key(KEY)]
#[case::organization(ORG)]
#[case::base("OPENAI_BASE_URL")]
#[tokio::test]
async fn live_openai_rejects_a_boolean(#[case] variable: &str) {
    let mut harness = Harness::new();
    harness.secrets = environment_only(&[(variable, "true")]);
    let call = request_for("openai/whisper-1");
    let result = harness
        .service()
        .transcription(&call, AudioFile::Bytes(&wav(1)))
        .await;
    let Err(TranscriptionError::Secret(LiveChainError::NotText { name })) = result else {
        panic!("the OpenAI slot requires text");
    };
    assert_eq!(name, variable);
    assert!(harness.dispatch.targets().is_empty());
}

#[tokio::test]
async fn live_atranscription_maps_a_managed_boolean_as_a_connection_error() {
    let reader = recording(&[(ORG, "True")]);
    let harness = managed(&reader);
    let call = request_for("openai/whisper-1");
    let result = harness
        .service()
        .atranscription(Some(&call.model), &call, AudioFile::Bytes(&wav(1)), true)
        .await;
    let Err(AsyncTranscriptionError::Exception(error)) = result else {
        panic!("the organization must be text");
    };
    assert!(matches!(error.class, ErrorClass::ApiConnection(_)));
    assert!(error.message.contains(ORG));
    assert_eq!(reads(&reader), ["OPENAI_BASE_URL", "OPENAI_API_BASE", ORG]);
}

#[tokio::test]
async fn live_custom_slug_cannot_claim_openai_credentials() {
    let reader = recording(&[(KEY, "private"), (ORG, "private")]);
    let harness = managed(&reader);
    let provider = ProviderIdentity::Custom(String::from("openai"));
    let credentials = openai_credentials(
        &provider,
        Some("https://custom.test/v1"),
        None,
        &harness.settings,
        &harness.secrets,
    )
    .await
    .unwrap();
    assert!(credentials.api_key.is_none());
    assert!(credentials.organization.is_none());
    assert!(reads(&reader).is_empty());
}

#[tokio::test]
async fn live_proxy_transcription_keeps_its_own_key_off_the_default_host() {
    let reader = recording(&[(KEY, "openai-key")]);
    let mut harness = managed(&reader);
    harness.environment.insert(
        String::from("LITELLM_PROXY_API_KEY"),
        String::from("proxy-key"),
    );
    let mut call = request_for("litellm_proxy/whisper-1");
    let default = transcribe(&harness, &call).await;
    assert_eq!(
        default.api_base.as_deref(),
        Some("https://api.openai.com/v1")
    );
    assert_eq!(default.api_key.as_deref(), Some("openai-key"));
    call.api_base = Some(String::from("https://proxy.test/v1"));
    let proxy = transcribe(&harness, &call).await;
    assert_eq!(proxy.api_base.as_deref(), Some("https://proxy.test/v1"));
    assert_eq!(proxy.api_key.as_deref(), Some("proxy-key"));
}

#[tokio::test]
async fn live_hosted_vllm_transcription_requires_a_destination() {
    let reader = recording(&[("OPENAI_API_BASE", "https://openai.test/v1")]);
    let mut harness = managed(&reader);
    harness.environment.insert(
        String::from("HOSTED_VLLM_API_KEY"),
        String::from("vllm-only"),
    );
    let call = request_for("hosted_vllm/whisper-1");
    let result = harness
        .service()
        .transcription(&call, AudioFile::Bytes(&wav(1)))
        .await;
    assert!(matches!(
        result,
        Err(TranscriptionError::MissingApiBase { .. })
    ));
    let wrapped = harness
        .service()
        .atranscription(Some(&call.model), &call, AudioFile::Bytes(&wav(1)), true)
        .await;
    let Err(AsyncTranscriptionError::Exception(error)) = wrapped else {
        panic!("a provider without a destination must fail before dispatch");
    };
    assert!(matches!(error.class, ErrorClass::BadRequest(_)));
    assert!(error.message.contains("api_base"));
    assert!(harness.dispatch.targets().is_empty());
    assert!(reads(&reader).is_empty());
    harness.settings.api_base = Some(String::from("https://vllm.test/v1"));
    let target = transcribe(&harness, &call).await;
    assert_eq!(target.api_base.as_deref(), Some("https://vllm.test/v1"));
    assert_eq!(target.api_key.as_deref(), Some("vllm-only"));
    assert!(reads(&reader).is_empty());
}

#[rstest]
#[case::sync(SuppliedClientKind::OpenAi, false)]
#[case::asynchronous(SuppliedClientKind::AsyncOpenAi, true)]
#[case::azure(SuppliedClientKind::AzureOpenAi, false)]
#[case::async_azure(SuppliedClientKind::AsyncAzureOpenAi, true)]
#[tokio::test]
async fn live_transcription_uses_the_supplied_sdk_endpoint(
    #[case] client: SuppliedClientKind,
    #[case] asynchronous: bool,
) {
    let reader = recording(&[
        (KEY, "private"),
        ("OPENAI_API_BASE", "https://openai.test/v1"),
    ]);
    let mut harness = managed(&reader);
    harness.environment.insert(
        String::from("HOSTED_VLLM_API_KEY"),
        String::from("vllm-only"),
    );
    let mut call = request_for("hosted_vllm/whisper-1");
    call.client = Some(client);
    let target = if asynchronous {
        harness.dispatch.reply(response(r#"{"text":"Hello"}"#));
        harness
            .service()
            .atranscription(Some(&call.model), &call, AudioFile::Bytes(&wav(1)), true)
            .await
            .unwrap();
        harness.dispatch.last()
    } else {
        transcribe(&harness, &call).await
    };
    assert_eq!(target.kind, TargetKind::OpenAi);
    assert_eq!(target.client, Some(client));
    assert_eq!(target.atranscription, asynchronous);
    assert!(target.api_base.is_none());
    assert!(target.api_key.is_none());
    assert!(reads(&reader).is_empty());
}

#[rstest]
#[case::http(SuppliedClientKind::HttpHandler, false)]
#[case::async_http(SuppliedClientKind::AsyncHttpHandler, true)]
#[case::sync_client_on_async_call(SuppliedClientKind::OpenAi, true)]
#[case::async_client_on_sync_call(SuppliedClientKind::AsyncOpenAi, false)]
#[tokio::test]
async fn live_transcription_requires_a_base_for_incompatible_clients(
    #[case] client: SuppliedClientKind,
    #[case] asynchronous: bool,
) {
    let reader = recording(&[(KEY, "private")]);
    let harness = managed(&reader);
    let mut call = request_for("hosted_vllm/whisper-1");
    call.client = Some(client);
    call.atranscription = Some(Json::Bool(asynchronous));
    let result = harness
        .service()
        .transcription(&call, AudioFile::Bytes(&wav(1)))
        .await;
    assert!(matches!(
        result,
        Err(TranscriptionError::MissingApiBase { .. })
    ));
    assert!(harness.dispatch.targets().is_empty());
    assert!(reads(&reader).is_empty());
}

#[tokio::test]
async fn live_groq_never_receives_openai_credentials() {
    let reader = recording(&[(KEY, "private"), (ORG, "private")]);
    let harness = managed(&reader);
    let target = transcribe(&harness, &request_for("groq/whisper-large-v3")).await;
    assert_eq!(target.kind, TargetKind::OpenAi);
    assert_eq!(
        target.api_base.as_deref(),
        Some("https://api.groq.com/openai/v1")
    );
    assert!(target.api_key.is_none());
    assert!(target.organization.is_none());
    assert!(reads(&reader).is_empty());
}

#[rstest]
#[case::soniox("soniox/stt", TargetKind::Soniox)]
#[case::native("xai/whisper", TargetKind::Native)]
#[tokio::test]
async fn live_other_providers_skip_openai_secrets(#[case] model: &str, #[case] kind: TargetKind) {
    let reader = recording(&[(KEY, "private"), (ORG, "private")]);
    let harness = managed(&reader);
    let target = transcribe(&harness, &request_for(model)).await;
    assert_eq!(target.kind, kind);
    assert!(target.api_key.is_none());
    assert!(target.organization.is_none());
    assert!(reads(&reader).is_empty());
}
