use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use rstest::rstest;
use secrecy::SecretString;

use super::super::call::SpeechCall;
use super::super::error::SpeechFailure;
use super::support::{
    Harness, RecordingTransport, SOURCE, ScriptedOperations, base_call, header, loaded_settings,
    named_voice,
};
use crate::api::resource_sdk_settings::live_chains::fixtures::{
    answer, every_name, managed, reads, recording,
};

const DEPLOYMENT_BASE: &str = "https://deployment.test/v1";

// a speech harness over these secrets and litellm_settings, with no case environment of its own
fn reading(source: &str, secrets: LiveSecrets) -> Harness<RecordingTransport> {
    Harness::new(
        loaded_settings(source, &[]),
        RecordingTransport::ok("audio/mpeg", &[1]),
        &[],
    )
    .secrets(secrets)
    .operations(ScriptedOperations::ok(b"audio"))
}

fn openai_call(base: Option<&str>) -> SpeechCall {
    SpeechCall {
        voice: Some(named_voice("alloy")),
        api_base: base.map(str::to_owned),
        ..base_call("openai/tts-1")
    }
}

fn azure_call() -> SpeechCall {
    SpeechCall {
        voice: Some(named_voice("alloy")),
        api_base: Some(String::from("https://azure.test")),
        api_version: Some(String::from("2024-06-01")),
        ..base_call("azure/tts")
    }
}

#[test]
fn live_a_hosted_openai_key_beats_the_map() {
    let reader = recording(&[("OPENAI_API_KEY", "sk-reader")]);
    let secrets = managed(
        &reader,
        &["OPENAI_API_KEY"],
        &[("OPENAI_API_KEY", "sk-map")],
    );
    let harness = reading(SOURCE, secrets);
    harness.run_ok(&openai_call(Some(DEPLOYMENT_BASE)));
    let sent = harness.transport.sent();
    assert_eq!(
        header(&sent[0], "authorization").as_deref(),
        Some("Bearer sk-reader")
    );
    assert_eq!(reads(&reader), ["OPENAI_API_KEY"]);
}

#[test]
fn live_a_rotated_openai_key_reaches_the_next_call() {
    let reader = recording(&[("OPENAI_API_KEY", "sk-first")]);
    let harness = reading(SOURCE, managed(&reader, &["OPENAI_API_KEY"], &[]));
    harness.run_ok(&openai_call(Some(DEPLOYMENT_BASE)));
    answer(&reader, "OPENAI_API_KEY", "sk-second");
    harness.run_ok(&openai_call(Some(DEPLOYMENT_BASE)));
    let sent = harness.transport.sent();
    assert_eq!(
        header(&sent[0], "authorization").as_deref(),
        Some("Bearer sk-first")
    );
    assert_eq!(
        header(&sent[1], "authorization").as_deref(),
        Some("Bearer sk-second")
    );
}

// base, key, organization and project in main.py's order, each asked only when its tiers are unset
#[rstest]
#[case::the_deployment_base_skips_both_base_names(
    SOURCE,
    Some(DEPLOYMENT_BASE),
    &["OPENAI_API_KEY", "OPENAI_ORGANIZATION", "OPENAI_PROJECT"]
)]
#[case::no_base_reads_both_base_names(
    SOURCE,
    None,
    &["OPENAI_BASE_URL", "OPENAI_API_BASE", "OPENAI_API_KEY", "OPENAI_ORGANIZATION", "OPENAI_PROJECT"]
)]
#[case::the_openai_key_global_skips_the_key_name(
    "litellm_settings: {openai_key: sk-global}\n",
    Some(DEPLOYMENT_BASE),
    &["OPENAI_ORGANIZATION", "OPENAI_PROJECT"]
)]
#[case::the_scope_globals_skip_their_names(
    "litellm_settings: {organization: org-global, project: proj-global}\n",
    Some(DEPLOYMENT_BASE),
    &["OPENAI_API_KEY"]
)]
fn live_the_openai_branch_reads_only_unset_tiers(
    #[case] source: &str,
    #[case] base: Option<&str>,
    #[case] expected: &[&str],
) {
    let reader = recording(&[
        ("OPENAI_API_BASE", "https://reader-base.test/v1"),
        ("OPENAI_API_KEY", "sk-reader"),
    ]);
    let harness = reading(source, every_name(&reader));
    harness.run_ok(&openai_call(base));
    assert_eq!(reads(&reader), expected);
    let sent = harness.transport.sent();
    let origin = base.unwrap_or("https://reader-base.test/v1");
    assert_eq!(sent[0].url.to_string(), format!("{origin}/audio/speech"));
}

#[test]
fn live_a_call_scope_skips_its_names() {
    let reader = recording(&[("OPENAI_API_KEY", "sk-reader")]);
    let harness = reading(SOURCE, every_name(&reader));
    let call = SpeechCall {
        organization: Some(String::from("org-call")),
        project: Some(String::from("proj-call")),
        ..openai_call(Some(DEPLOYMENT_BASE))
    };
    harness.run_ok(&call);
    assert_eq!(reads(&reader), ["OPENAI_API_KEY"]);
}

#[test]
fn live_a_boolean_openai_key_names_the_variable() {
    let reader = recording(&[("OPENAI_API_KEY", "True")]);
    let harness = reading(SOURCE, every_name(&reader));
    let failure = harness.run_err(&openai_call(Some(DEPLOYMENT_BASE)));
    assert!(
        failure.message.contains("OPENAI_API_KEY"),
        "{}",
        failure.message
    );
    assert_eq!(failure.failure, SpeechFailure::Class { class: "Exception" });
    assert!(harness.transport.sent().is_empty());
}

#[test]
fn live_a_missing_key_still_reads_both_scopes() {
    let reader = recording(&[]);
    let harness = reading(SOURCE, every_name(&reader));
    let failure = harness.run_err(&openai_call(Some(DEPLOYMENT_BASE)));
    assert_eq!(
        failure.failure,
        SpeechFailure::Class {
            class: "OpenAIError"
        }
    );
    assert_eq!(
        reads(&reader),
        ["OPENAI_API_KEY", "OPENAI_ORGANIZATION", "OPENAI_PROJECT"]
    );
}

// Azure OpenAI TTS: both key names in order, then AZURE_AD_TOKEN, since speech's optional_params carry no extra_body
#[rstest]
#[case::both_key_names_then_the_token(
    &[("AZURE_API_KEY", "sk-reader-azure")],
    &["AZURE_OPENAI_API_KEY", "AZURE_API_KEY", "AZURE_AD_TOKEN"],
    "sk-reader-azure"
)]
#[case::the_openai_named_key_skips_the_second(
    &[("AZURE_OPENAI_API_KEY", "sk-reader-openai"), ("AZURE_API_KEY", "sk-unread")],
    &["AZURE_OPENAI_API_KEY", "AZURE_AD_TOKEN"],
    "sk-reader-openai"
)]
fn live_azure_speech_reads_the_key_chain_then_the_token(
    #[case] held: &[(&str, &str)],
    #[case] expected: &[&str],
    #[case] key: &str,
) {
    let mut answers = held.to_vec();
    answers.push(("AZURE_AD_TOKEN", "reader-token"));
    let reader = recording(&answers);
    let harness = reading(SOURCE, every_name(&reader));
    harness.run_ok(&azure_call());
    assert_eq!(reads(&reader), expected);
    let executed = harness.operations.take();
    assert_eq!(executed[0].api_key.as_deref(), Some(key));
    assert_eq!(executed[0].azure_ad_token.as_deref(), Some("reader-token"));
    assert_eq!(executed[0].api_base.as_deref(), Some("https://azure.test"));
}

#[test]
fn live_azure_speech_reads_base_and_version_when_unset() {
    let reader = recording(&[
        ("AZURE_API_BASE", "https://reader-azure.test"),
        ("AZURE_API_VERSION", "2025-01-01"),
    ]);
    let harness = reading(
        "litellm_settings: {api_key: sk-global}\n",
        every_name(&reader),
    );
    let call = SpeechCall {
        api_base: None,
        api_version: None,
        ..azure_call()
    };
    harness.run_ok(&call);
    assert_eq!(
        reads(&reader),
        ["AZURE_API_BASE", "AZURE_API_VERSION", "AZURE_AD_TOKEN"]
    );
    let executed = harness.operations.take();
    assert_eq!(
        executed[0].api_base.as_deref(),
        Some("https://reader-azure.test")
    );
    assert_eq!(executed[0].api_version.as_deref(), Some("2025-01-01"));
    assert_eq!(executed[0].api_key.as_deref(), Some("sk-global"));
}

#[rstest]
#[case::vertex("vertex_ai/tts-model")]
#[case::elevenlabs("elevenlabs/eleven_multilingual_v2")]
fn live_a_branch_without_names_reads_nothing(#[case] model: &str) {
    let reader = recording(&[]);
    let harness = reading(SOURCE, every_name(&reader));
    let call = SpeechCall {
        voice: Some(named_voice("alloy")),
        api_key: Some(SecretString::from("sk-call")),
        ..base_call(model)
    };
    harness.run_ok(&call);
    assert_eq!(reads(&reader), Vec::<String>::new());
}
