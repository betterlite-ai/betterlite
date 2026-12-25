use betterlite_models::controls::json_value::JsonValue;
use betterlite_openai::api::audio_file_input::AudioFile;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;

use super::support::request_for;
use super::{Harness, TargetKind, header_map, params, response, runtime, secret, value, wav};
use crate::api::resource_sdk_settings::live_chains::LiveChainError;
use crate::api::resource_sdk_settings::live_chains::fixtures::{
    environment_only, every_name, reads, recording,
};
use crate::api::transcription_call::call::TranscriptionCall;
use crate::api::transcription_call::error::TranscriptionError;

// one transcription over these secrets, answered by the recorder, that the test reads back as the last target
async fn transcribe(harness: &Harness, call: &TranscriptionCall) {
    harness.dispatch.reply(response(r#"{"text":"Hello"}"#));
    harness
        .service()
        .transcription(call, AudioFile::Bytes(&wav(1)))
        .await
        .expect("the transcription succeeds");
}

fn reading(secrets: LiveSecrets) -> Harness {
    let mut harness = Harness::new();
    harness.secrets = secrets;
    harness
}

fn azure_call(base: Option<&str>, version: Option<&str>) -> TranscriptionCall {
    let mut call = request_for("azure/whisper");
    call.api_base = base.map(str::to_owned);
    call.api_version = version.map(str::to_owned);
    call
}

fn openai_call() -> TranscriptionCall {
    let mut call = request_for("openai/whisper-1");
    call.api_base = Some(String::from("https://deployment.test/v1"));
    call
}

#[test]
fn live_the_credential_tiers_keep_their_precedence() {
    runtime().block_on(async {
        let mut harness = Harness::new();
        harness.settings.api_base = Some(String::from("https://global.test/v1"));
        harness.settings.api_key = Some(secret("global-key"));
        harness.settings.openai_key = Some(secret("openai-key"));
        harness.secrets = environment_only(&[
            ("OPENAI_API_KEY", "env-key"),
            ("OPENAI_ORGANIZATION", "env-org"),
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
        harness.secrets = environment_only(&[
            ("OPENAI_API_KEY", "env-key"),
            ("OPENAI_ORGANIZATION", "env-org"),
            ("OPENAI_BASE_URL", "https://env-base.test/v1"),
        ]);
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
            ("AZURE_API_KEY", "env-azure-key"),
            ("AZURE_OPENAI_API_KEY", "env-azure-openai-key"),
            ("AZURE_AD_TOKEN", "env-token"),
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
            ("AZURE_AD_TOKEN", "env-token"),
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

// get_secret_str for every Azure name: base and version only when unset, the token before the key, no AZURE_OPENAI_API_KEY
#[rstest]
#[case::base_and_version_on_the_call(
    Some("https://azure.test"),
    Some("2024-06-01"),
    &["AZURE_AD_TOKEN", "AZURE_API_KEY"]
)]
#[case::no_base_or_version(
    None,
    None,
    &["AZURE_API_BASE", "AZURE_API_VERSION", "AZURE_AD_TOKEN", "AZURE_API_KEY"]
)]
fn live_azure_reads_the_token_before_the_key(
    #[case] base: Option<&str>,
    #[case] version: Option<&str>,
    #[case] expected: &[&str],
) {
    runtime().block_on(async {
        let reader = recording(&[
            ("AZURE_API_BASE", "https://reader-azure.test"),
            ("AZURE_API_VERSION", "2025-01-01"),
            ("AZURE_OPENAI_API_KEY", "sk-unread"),
            ("AZURE_API_KEY", "sk-reader"),
        ]);
        let harness = reading(every_name(&reader));
        transcribe(&harness, &azure_call(base, version)).await;
        assert_eq!(reads(&reader), expected);
        let target = harness.dispatch.last();
        assert_eq!(target.kind, TargetKind::Azure);
        assert_eq!(target.api_key.as_deref(), Some("sk-reader"));
        let origin = base.unwrap_or("https://reader-azure.test");
        assert_eq!(target.api_base.as_deref(), Some(origin));
        assert_eq!(
            target.api_version.as_deref(),
            Some(version.unwrap_or("2025-01-01"))
        );
    });
}

#[test]
fn live_the_call_token_skips_the_token_name() {
    runtime().block_on(async {
        let reader = recording(&[("AZURE_AD_TOKEN", "reader-token")]);
        let harness = reading(every_name(&reader));
        let mut call = azure_call(Some("https://azure.test"), Some("2024-06-01"));
        call.azure_ad_token = Some(secret("call-token"));
        transcribe(&harness, &call).await;
        assert_eq!(reads(&reader), ["AZURE_API_KEY"]);
        assert_eq!(
            harness.dispatch.last().azure_ad_token.as_deref(),
            Some("call-token")
        );
    });
}

#[test]
fn live_a_boolean_azure_key_is_unset() {
    runtime().block_on(async {
        let reader = recording(&[("AZURE_API_KEY", "True")]);
        let harness = reading(every_name(&reader));
        transcribe(
            &harness,
            &azure_call(Some("https://azure.test"), Some("2024-06-01")),
        )
        .await;
        assert_eq!(harness.dispatch.last().api_key, None);
    });
}

// the OpenAI transport reads the organization, then the key, through get_secret
#[rstest]
#[case::no_globals(None, &["OPENAI_ORGANIZATION", "OPENAI_API_KEY"], Some("reader-org"))]
#[case::the_organization_global(
    Some("global-org"),
    &["OPENAI_API_KEY"],
    Some("global-org")
)]
fn live_openai_reads_the_organization_then_the_key(
    #[case] organization: Option<&str>,
    #[case] expected: &[&str],
    #[case] sent_organization: Option<&str>,
) {
    let held = [
        ("OPENAI_ORGANIZATION", "reader-org"),
        ("OPENAI_API_KEY", "sk-reader"),
    ];
    let reader = recording(&held);
    let mut harness = reading(every_name(&reader));
    harness.settings.organization = organization.map(str::to_owned);
    runtime().block_on(transcribe(&harness, &openai_call()));
    let target = harness.dispatch.last();
    assert_eq!(target.organization.as_deref(), sent_organization);
    assert_eq!(target.api_key.as_deref(), Some("sk-reader"));
    assert_eq!(reads(&reader), expected);
}

#[test]
fn live_a_boolean_openai_key_names_the_variable() {
    runtime().block_on(async {
        let reader = recording(&[("OPENAI_API_KEY", "True")]);
        let harness = reading(every_name(&reader));
        let answer = harness
            .service()
            .transcription(&openai_call(), AudioFile::Bytes(&wav(1)))
            .await;
        let Err(TranscriptionError::Secret(LiveChainError::NotText { name })) = answer else {
            panic!("a boolean OPENAI_API_KEY is refused");
        };
        assert_eq!(name, "OPENAI_API_KEY");
    });
}

// soniox takes its own branch, and groq stops its chain at litellm.api_key (B9210)
#[rstest]
#[case::soniox("soniox/stt")]
#[case::groq("groq/whisper-large-v3")]
fn live_a_branch_without_names_reads_nothing(#[case] model: &str) {
    runtime().block_on(async {
        let reader = recording(&[]);
        let mut harness = reading(every_name(&reader));
        harness.settings.api_key = Some(secret("litellm-key"));
        transcribe(&harness, &request_for(model)).await;
        assert_eq!(reads(&reader), Vec::<String>::new());
    });
}
