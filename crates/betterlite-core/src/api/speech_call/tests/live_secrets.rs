#![cfg(test)]

use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::speech_call::Settings;
use betterlite_error::error::ErrorClass;
use betterlite_http::client_kind::ClientKind;
use betterlite_models::resolution::{ResolutionContext, ResolutionRequest, ResolvedModel, resolve};
use betterlite_openai::speech::client::{SuppliedClient, normalize_base};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::branches::SpeechBranches as _;
use super::super::call::SpeechCall;
use super::super::error::SpeechFailure;
use super::super::operations::SpeechOperationKind;
use super::super::service::BranchCall;
use super::support::{
    Fixture, Harness, RecordingTransport, base_call, header, loaded_settings, logging_state,
    named_voice, object, redactor, runtime,
};
use crate::api::resource_sdk_settings::live_chains::fixtures::{answer, managed, reads, recording};
use crate::api::speech_call_plan::error::AspeechError;

const KEY: &str = "OPENAI_API_KEY";
const ORGANIZATION: &str = "OPENAI_ORGANIZATION";
const PROJECT: &str = "OPENAI_PROJECT";
const AZURE_KEY: &str = "AZURE_API_KEY";
const FIRST_KEY: &str = "AZURE_OPENAI_API_KEY";
const TOKEN: &str = "AZURE_AD_TOKEN";

fn speech(reader: &Arc<RecordingReader>) -> Harness<RecordingTransport> {
    let mut harness = Harness::new(
        Settings::default(),
        RecordingTransport::ok("audio/mpeg", &[1]),
        &[],
    );
    harness.secrets = live_with_reader(Arc::clone(reader), None, Arc::default());
    harness
}

fn request(model: &str) -> SpeechCall {
    SpeechCall {
        voice: Some(named_voice("alloy")),
        api_base: Some(String::from("https://speech.test/v1")),
        ..base_call(model)
    }
}

fn resolve_call(call: &SpeechCall, context: &ResolutionContext<'_>) -> ResolvedModel {
    resolve(
        &ResolutionRequest {
            model: &call.model,
            api_base: call.api_base.as_deref(),
            api_key: call.api_key.as_ref(),
            custom_llm_provider: call.custom_llm_provider.as_deref(),
        },
        context,
    )
    .unwrap()
}

#[test]
fn live_speech_rotates_the_hosted_key() {
    let reader = recording(&[(KEY, "first")]);
    let mut harness = speech(&reader);
    harness.secrets = managed(&reader, &[KEY], &[(KEY, "local")]);
    let call = request("openai/tts-1");
    harness.run_ok(&call);
    answer(&reader, KEY, "second");
    harness.run_ok(&call);
    let sent = harness.transport.sent();
    assert_eq!(sent.len(), 2);
    assert_eq!(
        header(&sent[0], "authorization").as_deref(),
        Some("Bearer first")
    );
    assert_eq!(
        header(&sent[1], "authorization").as_deref(),
        Some("Bearer second")
    );
    assert_eq!(reads(&reader), [KEY, KEY]);
}

#[test]
fn live_speech_asks_for_key_before_scopes() {
    let reader = recording(&[(KEY, "managed")]);
    let harness = speech(&reader);
    harness.run_ok(&request("openai/tts-1"));
    assert_eq!(reads(&reader), [KEY, ORGANIZATION, PROJECT]);
    let sent = harness.transport.sent();
    assert_eq!(sent[0].url.as_str(), "https://speech.test/v1/audio/speech");
}

#[rstest]
#[case::environment("groq/playai-tts", "litellm_settings: {}", false)]
#[case::managed("groq/playai-tts", "litellm_settings: {}", true)]
#[case::configured("groq/playai-tts", "litellm_settings: {openai_key: openai-only}", true)]
fn live_speech_isolates_openai_credentials(
    #[case] model: &str,
    #[case] source: &str,
    #[case] use_manager: bool,
) {
    let reader = recording(&[
        (KEY, "private"),
        (ORGANIZATION, "private"),
        (PROJECT, "private"),
    ]);
    let variables = [(KEY, "openai-only")];
    let mut harness = Harness::new(
        loaded_settings(source, &variables),
        RecordingTransport::ok("audio/mpeg", &[1]),
        &variables,
    );
    if use_manager {
        harness.secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    }
    let failure = harness.run_err(&request(model));
    assert_eq!(
        failure.failure,
        SpeechFailure::Class {
            class: "OpenAIError"
        }
    );
    assert!(reads(&reader).is_empty());
    assert!(harness.transport.sent().is_empty());
}

#[rstest]
#[case::managed(&[], None, None, "Bearer proxy-master", &[KEY])]
#[case::proxy(&[("LITELLM_PROXY_API_KEY", "proxy-key")], None, None, "Bearer proxy-master", &[KEY])]
#[case::configured(&[("LITELLM_PROXY_API_KEY", "proxy-key")], None, Some("configured"), "Bearer configured", &[])]
#[case::global(&[("LITELLM_PROXY_API_KEY", "proxy-key")], Some("global"), Some("configured"), "Bearer global", &[])]
fn live_proxy_uses_the_hosted_openai_master_key(
    #[case] variables: &[(&str, &str)],
    #[case] global: Option<&str>,
    #[case] configured: Option<&str>,
    #[case] expected: &str,
    #[case] names: &[&str],
) {
    let reader = recording(&[(KEY, "proxy-master")]);
    let mut harness = speech(&reader);
    harness.fixture = Fixture::with_environment(variables);
    harness.settings.api_key = global.map(SecretString::from);
    harness.settings.openai_key = configured.map(SecretString::from);
    harness.secrets = managed(&reader, &[KEY], &[(KEY, "stale")]);
    let mut call = request("litellm_proxy/tts-1");
    call.api_base = Some(String::from("https://proxy.test/v1"));
    harness.run_ok(&call);
    let sent = harness.transport.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].url.as_str(), "https://proxy.test/v1/audio/speech");
    assert_eq!(header(&sent[0], "authorization").as_deref(), Some(expected));
    assert_eq!(reads(&reader), names);
}

#[rstest]
#[case::default_host(None)]
#[case::proxy(Some("https://proxy.test/v1"))]
fn live_proxy_speech_ignores_a_dynamic_key_alone(#[case] base: Option<&str>) {
    let reader = recording(&[]);
    let mut harness = speech(&reader);
    harness.fixture = Fixture::with_environment(&[("LITELLM_PROXY_API_KEY", "proxy-key")]);
    harness.secrets = managed(&reader, &[KEY], &[]);
    let mut call = request("litellm_proxy/tts-1");
    call.api_base = base.map(str::to_owned);
    let resolved = resolve_call(&call, &harness.fixture.context());
    assert_eq!(resolved.api_key.unwrap().expose_secret(), "proxy-key");
    let failure = harness.run_err(&call);
    assert_eq!(
        failure.failure,
        SpeechFailure::Class {
            class: "OpenAIError"
        }
    );
    assert_eq!(reads(&reader), [KEY]);
    assert!(harness.transport.sent().is_empty());
}

#[rstest]
#[case::absent(None, &[])]
#[case::empty(Some(""), &[("OPENAI_BASE_URL", "https://openai.test/v1")])]
fn live_hosted_vllm_speech_requires_a_destination(
    #[case] base: Option<&str>,
    #[case] openai: &[(&str, &str)],
) {
    let reader = recording(openai);
    let mut harness = speech(&reader);
    harness.fixture = Fixture::with_environment(&[("HOSTED_VLLM_API_KEY", "vllm-only")]);
    let mut call = request("hosted_vllm/tts-1");
    call.api_base = base.map(str::to_owned);
    let failure = harness.run_err(&call);
    assert!(matches!(
        failure.failure,
        SpeechFailure::Mapped(ErrorClass::BadRequest(_))
    ));
    assert!(failure.message.contains("api_base"));
    assert!(!failure.message.contains("vllm-only"));
    assert!(reads(&reader).is_empty());
    assert!(harness.transport.sent().is_empty());
}

#[test]
fn live_hosted_vllm_speech_uses_an_explicit_global_base() {
    let reader = recording(&[(KEY, "private")]);
    let mut harness = speech(&reader);
    harness.fixture = Fixture::with_environment(&[("HOSTED_VLLM_API_KEY", "vllm-only")]);
    harness.settings.api_base = Some(String::from("https://vllm.test/v1"));
    let mut call = request("hosted_vllm/tts-1");
    call.api_base = None;
    harness.run_ok(&call);
    let sent = harness.transport.sent();
    assert_eq!(sent[0].url.as_str(), "https://vllm.test/v1/audio/speech");
    assert_eq!(
        header(&sent[0], "authorization").as_deref(),
        Some("Bearer vllm-only")
    );
    assert!(reads(&reader).is_empty());
}

#[rstest]
#[case::groq("groq/playai-tts", "litellm_settings: {openai_key: unrelated}", &[])]
#[case::hosted_vllm("hosted_vllm/tts-1", "litellm_settings: {}", &[])]
#[case::openai("openai/tts-1", "litellm_settings: {}", &["OPENAI_BASE_URL", "OPENAI_API_BASE", KEY, ORGANIZATION, PROJECT])]
fn live_supplied_speech_client_uses_its_own_key(
    #[case] model: &str,
    #[case] source: &str,
    #[case] expected_reads: &[&str],
) {
    let reader = recording(&[]);
    let mut harness = speech(&reader);
    harness.settings = loaded_settings(source, &[]);
    let mut call = request(model);
    call.api_base = None;
    call.client = Some(SuppliedClient {
        kind: ClientKind::Sync,
        api_key: Some(SecretString::from("client-key")),
        base_url: normalize_base("https://client.test/v1").unwrap(),
        timeout: Duration::from_secs(5),
        max_retries: 1,
        organization: Some(String::from("client-org")),
        project: Some(String::from("client-project")),
    });
    harness.run_ok(&call);
    let sent = harness.transport.sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].url.as_str(), "https://client.test/v1/audio/speech");
    assert_eq!(
        header(&sent[0], "authorization").as_deref(),
        Some("Bearer client-key")
    );
    assert_eq!(
        header(&sent[0], "openai-organization").as_deref(),
        Some("client-org")
    );
    assert_eq!(
        header(&sent[0], "openai-project").as_deref(),
        Some("client-project")
    );
    assert_eq!(reads(&reader), expected_reads);
}

#[rstest]
#[case::generic(&[], Some("shared"), "Bearer shared")]
#[case::global_before_provider(&[("GROQ_API_KEY", "groq")], Some("shared"), "Bearer shared")]
#[case::provider(&[("GROQ_API_KEY", "groq")], None, "Bearer groq")]
fn live_groq_speech_accepts_the_generic_key_and_skips_openai_scopes(
    #[case] variables: &[(&str, &str)],
    #[case] global: Option<&str>,
    #[case] expected: &str,
) {
    let reader = recording(&[(KEY, "private")]);
    let mut harness = speech(&reader);
    harness.fixture = Fixture::with_environment(variables);
    harness.settings.api_key = global.map(SecretString::from);
    harness.settings.openai_key = Some(SecretString::from("private"));
    let mut call = request("groq/playai-tts");
    call.api_base = None;
    harness.run_ok(&call);
    let sent = harness.transport.sent();
    assert_eq!(
        sent[0].url.as_str(),
        "https://api.groq.com/openai/v1/audio/speech"
    );
    assert_eq!(header(&sent[0], "authorization").as_deref(), Some(expected));
    assert!(reads(&reader).is_empty());
}

#[test]
fn live_inferred_groq_speech_prefers_the_caller_key() {
    let reader = recording(&[(KEY, "private")]);
    let mut harness = speech(&reader);
    harness.fixture = Fixture::with_environment(&[("GROQ_API_KEY", "provider-key")]);
    harness.settings.api_key = Some(SecretString::from("global-key"));
    let mut call = request("playai-tts");
    call.api_base = Some(String::from("https://api.groq.com/openai/v1"));
    call.api_key = Some(SecretString::from("caller-key"));
    let resolved = resolve_call(&call, &harness.fixture.context());
    assert_eq!(resolved.api_key.unwrap().expose_secret(), "provider-key");
    harness.run_ok(&call);
    let sent = harness.transport.sent();
    assert_eq!(
        sent[0].url.as_str(),
        "https://api.groq.com/openai/v1/audio/speech"
    );
    assert_eq!(
        header(&sent[0], "authorization").as_deref(),
        Some("Bearer caller-key")
    );
    assert!(reads(&reader).is_empty());
}

#[test]
fn live_speech_base_falls_through_to_the_map() {
    let reader = recording(&[(KEY, "managed"), ("OPENAI_BASE_URL", "")]);
    let harness = speech(&reader);
    harness.secrets.environment.try_lock().unwrap().insert(
        String::from("OPENAI_API_BASE"),
        String::from("https://map.test/v1"),
    );
    let mut call = request("openai/tts-1");
    call.api_base = None;
    harness.run_ok(&call);
    assert_eq!(
        reads(&reader),
        [
            "OPENAI_BASE_URL",
            "OPENAI_API_BASE",
            KEY,
            ORGANIZATION,
            PROJECT
        ]
    );
    assert_eq!(
        harness.transport.sent()[0].url.as_str(),
        "https://map.test/v1/audio/speech"
    );
}

#[test]
fn live_speech_configured_key_skips_the_manager() {
    let reader = recording(&[(KEY, "unused")]);
    let mut harness = speech(&reader);
    harness.settings = loaded_settings("litellm_settings: {openai_key: global}", &[]);
    harness.run_ok(&request("openai/tts-1"));
    assert_eq!(reads(&reader), [ORGANIZATION, PROJECT]);
    assert_eq!(
        header(&harness.transport.sent()[0], "authorization").as_deref(),
        Some("Bearer global")
    );
}

#[test]
fn live_speech_missing_key_still_reads_scopes() {
    let reader = recording(&[]);
    let harness = speech(&reader);
    let failure = harness.run_err(&request("openai/tts-1"));
    assert_eq!(reads(&reader), [KEY, ORGANIZATION, PROJECT]);
    assert_eq!(
        failure.failure,
        SpeechFailure::Class {
            class: "OpenAIError"
        }
    );
    assert!(harness.transport.sent().is_empty());
}

#[rstest]
#[case::openai("openai/tts-1", KEY)]
#[case::azure("azure/tts", FIRST_KEY)]
#[case::token("azure/tts", TOKEN)]
fn live_speech_rejects_a_boolean(#[case] model: &str, #[case] name: &str) {
    let harness = Harness::new(
        Settings::default(),
        RecordingTransport::ok("audio/mpeg", &[1]),
        &[(name, "true")],
    );
    let failure = harness.run_err(&request(model));
    assert_eq!(failure.failure, SpeechFailure::Class { class: "Exception" });
    assert!(failure.message.contains(name));
    assert!(harness.transport.sent().is_empty());
    assert!(harness.operations.take().is_empty());
}

#[test]
fn live_aspeech_maps_a_managed_boolean_as_a_connection_error() {
    let reader = recording(&[(KEY, "True")]);
    let harness = speech(&reader);
    let call = request("openai/tts-1");
    let context = harness.fixture.context();
    let resolved = resolve_call(&call, &context);
    let dispatch = harness.dispatch(&context);
    let Err(error) = runtime().block_on(dispatch.dispatch(&call, &resolved, &mut logging_state()))
    else {
        panic!("a boolean key cannot reach the client");
    };
    let raised = AspeechError::Raised {
        model: call.model,
        provider: String::from("openai"),
        error,
    };
    let exception = raised.exception(&redactor()).unwrap();
    assert!(matches!(
        exception.failure,
        SpeechFailure::Mapped(ErrorClass::ApiConnection(_))
    ));
    assert!(exception.message.contains(KEY));
    assert_eq!(reads(&reader), [KEY]);
}

#[test]
fn live_azure_speech_uses_both_key_names_then_token() {
    let reader = recording(&[(AZURE_KEY, "second"), (TOKEN, "token")]);
    let harness = speech(&reader);
    let mut call = request("azure/tts");
    call.api_version = Some(String::from("2024-06-01"));
    harness.run_ok(&call);
    assert_eq!(reads(&reader), [FIRST_KEY, AZURE_KEY, TOKEN]);
    let sent = harness.operations.take();
    assert_eq!(sent[0].api_key.as_deref(), Some("second"));
    assert_eq!(sent[0].azure_ad_token.as_deref(), Some("token"));
}

#[test]
fn live_azure_speech_reads_base_and_version_before_first_key() {
    let reader = recording(&[
        ("AZURE_API_BASE", "https://azure.test"),
        ("AZURE_API_VERSION", "2024-06-01"),
        (FIRST_KEY, "first"),
        (AZURE_KEY, "unused"),
    ]);
    let harness = speech(&reader);
    let mut call = request("azure/tts");
    call.api_base = None;
    harness.run_ok(&call);
    assert_eq!(
        reads(&reader),
        ["AZURE_API_BASE", "AZURE_API_VERSION", FIRST_KEY, TOKEN]
    );
    let sent = harness.operations.take();
    assert_eq!(sent[0].api_key.as_deref(), Some("first"));
    assert_eq!(sent[0].api_base.as_deref(), Some("https://azure.test"));
    assert_eq!(sent[0].api_version.as_deref(), Some("2024-06-01"));
}

#[rstest]
#[case::supplied("body-token", "body-token", &[FIRST_KEY])]
#[case::empty("", "fallback", &[FIRST_KEY, TOKEN])]
fn live_azure_speech_pops_the_body_token(
    #[case] token: &str,
    #[case] expected: &str,
    #[case] names: &[&str],
) {
    let reader = recording(&[(FIRST_KEY, "key"), (TOKEN, "fallback")]);
    let harness = speech(&reader);
    let mut call = request("azure/tts");
    call.api_version = Some(String::from("2024-06-01"));
    let context = harness.fixture.context();
    let dispatch = harness.dispatch(&context);
    let resolved = resolve_call(&call, &context);
    let branch = BranchCall {
        call: &call,
        resolved: &resolved,
        voice: call.voice.clone(),
        optional_params: object(&format!(
            r#"{{"extra_body":{{"azure_ad_token":"{token}","other":1}}}}"#
        )),
        litellm_params: object("{}"),
        kwargs: object("{}"),
        selected: None,
    };
    let mut operation = dispatch.operation(&branch, SpeechOperationKind::AzureOpenAi);
    runtime()
        .block_on(dispatch.azure_credentials(&branch, &mut operation))
        .unwrap();
    assert_eq!(operation.azure_ad_token.unwrap().expose_secret(), expected);
    assert_eq!(
        operation.optional_params,
        object(r#"{"extra_body":{"other":1}}"#)
    );
    assert_eq!(reads(&reader), names);
}

#[test]
fn live_elevenlabs_skips_openai_and_azure() {
    let reader = recording(&[]);
    let harness = speech(&reader);
    harness.run_ok(&request("elevenlabs/eleven_multilingual_v2"));
    assert!(reads(&reader).is_empty());
    assert_eq!(harness.operations.take()[0].provider, "elevenlabs");
}
