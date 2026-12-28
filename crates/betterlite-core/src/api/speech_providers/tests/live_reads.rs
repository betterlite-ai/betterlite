#![cfg(test)]

pub(super) mod http;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::speech_call::Settings;
use betterlite_config::types::{GeneralSettings, LiteLlmParams};
use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_sigv4::credentials::Credentials;
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;

use super::super::live_reads::{AudioProvider, CallValues, provider_answers};
use super::super::operations::ProviderSpeechOperations;
use super::{ElevenLabsSpeechConfig, SpeechRequestCapture, eleven_operation, object};
use crate::api::deepgram::transcription::request::{API_BASE_VARIABLE, API_KEY_VARIABLE};
use crate::api::polly::speech::config::PollySpeechConfig;
use crate::api::polly::speech::credentials::{CredentialResolver, CredentialSources};
use crate::api::polly::speech::error::SpeechError;
use crate::api::polly::speech::region::{AWS_REGION, AWS_REGION_NAME};
use crate::api::speech_call::operations::SpeechOperation;
use crate::api::speech_call::operations::SpeechOperations as _;

const ELEVENLABS: [&str; 2] = [LiteLlmParams::API_KEY_VAR, LiteLlmParams::API_BASE_VAR];
const SONIOX: [&str; 2] = [GeneralSettings::API_KEY_VAR, GeneralSettings::API_BASE_VAR];
const EMPTY: CallValues<'static> = CallValues {
    api_key: None,
    api_base: None,
    settings_keys: [None, None],
    explicit_region: false,
};

#[rstest]
#[case::speech(AudioProvider::ElevenLabsSpeech, ELEVENLABS)]
#[case::scribe(AudioProvider::ElevenLabsTranscription, ELEVENLABS)]
#[case::deepgram(AudioProvider::Deepgram, [API_KEY_VARIABLE, API_BASE_VARIABLE])]
#[case::soniox(AudioProvider::Soniox, SONIOX)]
#[case::polly(AudioProvider::AwsPolly, [AWS_REGION_NAME, AWS_REGION])]
#[tokio::test]
async fn live_missing_values_in_order(
    #[case] provider: AudioProvider,
    #[case] expected: [&str; 2],
) {
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let answers = provider_answers(provider, &EMPTY, &secrets).await.unwrap();
    assert!(answers.is_empty());
    assert_eq!(*reader.reads.lock().unwrap(), expected);
}

#[tokio::test]
async fn live_speech_key_tiers() {
    let [key, base] = ELEVENLABS;
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let empty = SecretString::from("");
    let configured = SecretString::from("given");
    let mut call = CallValues {
        api_key: Some(&empty),
        settings_keys: [Some(&empty), Some(&empty)],
        api_base: Some(""),
        ..EMPTY
    };
    provider_answers(AudioProvider::ElevenLabsSpeech, &call, &secrets)
        .await
        .unwrap();
    assert_eq!(*reader.reads.lock().unwrap(), [key, base]);
    call.settings_keys = [None, Some(&configured)];
    provider_answers(AudioProvider::ElevenLabsSpeech, &call, &secrets)
        .await
        .unwrap();
    assert_eq!(*reader.reads.lock().unwrap(), [key, base, base]);
    call.settings_keys = [Some(&configured), None];
    call.api_base = Some("https://voice.test");
    provider_answers(AudioProvider::ElevenLabsSpeech, &call, &secrets)
        .await
        .unwrap();
    call.settings_keys = [None, None];
    call.api_key = Some(&configured);
    provider_answers(AudioProvider::ElevenLabsSpeech, &call, &secrets)
        .await
        .unwrap();
    assert_eq!(*reader.reads.lock().unwrap(), [key, base, base]);
}

#[rstest]
#[case::scribe(AudioProvider::ElevenLabsTranscription, ELEVENLABS)]
#[case::deepgram(AudioProvider::Deepgram, [API_KEY_VARIABLE, API_BASE_VARIABLE])]
#[tokio::test]
async fn live_transcription_empty_base(#[case] provider: AudioProvider, #[case] names: [&str; 2]) {
    let [key, _base] = names;
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let empty = SecretString::from("");
    let unused = SecretString::from("unused");
    let call = CallValues {
        api_key: Some(&empty),
        settings_keys: [Some(&unused), None],
        api_base: Some(""),
        ..EMPTY
    };
    provider_answers(provider, &call, &secrets).await.unwrap();
    assert_eq!(*reader.reads.lock().unwrap(), [key]);
}

#[rstest]
#[case::scribe(AudioProvider::ElevenLabsTranscription)]
#[case::deepgram(AudioProvider::Deepgram)]
#[case::soniox(AudioProvider::Soniox)]
#[tokio::test]
async fn live_transcription_supplied(#[case] provider: AudioProvider) {
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let key = SecretString::from("given");
    let call = CallValues {
        api_key: Some(&key),
        api_base: Some("https://audio.test"),
        ..EMPTY
    };
    provider_answers(provider, &call, &secrets).await.unwrap();
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_soniox_empty_values() {
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let empty = SecretString::from("");
    let call = CallValues {
        api_key: Some(&empty),
        api_base: Some(""),
        ..EMPTY
    };
    provider_answers(AudioProvider::Soniox, &call, &secrets)
        .await
        .unwrap();
    assert_eq!(*reader.reads.lock().unwrap(), SONIOX);
}

#[tokio::test]
async fn live_polly_text_only() {
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend([
        (AWS_REGION_NAME.to_owned(), String::new()),
        (AWS_REGION.to_owned(), String::from("True")),
    ]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let explicit = CallValues {
        explicit_region: true,
        ..EMPTY
    };
    let skipped = provider_answers(AudioProvider::AwsPolly, &explicit, &secrets)
        .await
        .unwrap();
    assert!(skipped.is_empty());
    assert!(reader.reads.lock().unwrap().is_empty());
    let answers = provider_answers(AudioProvider::AwsPolly, &EMPTY, &secrets)
        .await
        .unwrap();
    assert_eq!(*reader.reads.lock().unwrap(), [AWS_REGION_NAME, AWS_REGION]);
    assert_eq!(
        answers,
        BTreeMap::from([(AWS_REGION_NAME.to_owned(), String::new())])
    );
}

#[tokio::test]
async fn live_polly_environment_bool() {
    let local = LiveSecrets {
        lookup: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(AsyncMutex::new(BTreeMap::from([(
            AWS_REGION.to_owned(),
            String::from("true"),
        )]))),
    };
    assert!(
        provider_answers(AudioProvider::AwsPolly, &EMPTY, &local)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn live_allowlist_and_rotation() {
    let [key, base] = ELEVENLABS;
    let reader = Arc::new(RecordingReader::default());
    let secrets = live_with_reader(
        Arc::clone(&reader),
        Some(vec![key.to_owned()]),
        Arc::default(),
    );
    secrets.environment.lock().await.extend([
        (key.to_owned(), String::from("shadowed")),
        (base.to_owned(), String::from("https://local.test")),
    ]);
    reader
        .answers
        .lock()
        .unwrap()
        .insert(key.to_owned(), String::from("first"));
    let first = provider_answers(AudioProvider::ElevenLabsSpeech, &EMPTY, &secrets)
        .await
        .unwrap();
    assert_eq!(first[key], "first");
    assert_eq!(first[base], "https://local.test");
    reader
        .answers
        .lock()
        .unwrap()
        .insert(key.to_owned(), String::from("second"));
    let next = provider_answers(AudioProvider::ElevenLabsSpeech, &EMPTY, &secrets)
        .await
        .unwrap();
    assert_eq!(next[key], "second");
    assert_eq!(*reader.reads.lock().unwrap(), [key, key]);
}

fn polly_operation() -> SpeechOperation<'static> {
    let mut polly = eleven_operation(&PollySpeechConfig);
    polly.provider = String::from("aws_polly");
    polly.model = String::from("polly");
    polly.config_tag = Some(TextToSpeechConfigTag::AWSPolly);
    polly.litellm_params = object("{}");
    polly.optional_params = object("{}");
    polly
}

struct SigningCredentials;

#[async_trait]
impl CredentialResolver for SigningCredentials {
    async fn resolve(&self, _sources: &CredentialSources<'_>) -> Result<Credentials, SpeechError> {
        Ok(Credentials {
            access_key_id: SecretString::from("access"),
            secret_access_key: SecretString::from("secret"),
            session_token: None,
        })
    }
}

#[tokio::test]
async fn live_provider_requests() {
    let [key, base] = ELEVENLABS;
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend([
        (key.to_owned(), String::from("managed")),
        (base.to_owned(), String::from("https://voice.test/")),
        (AWS_REGION_NAME.to_owned(), String::from("eu-west-2")),
        (AWS_REGION.to_owned(), String::from("eu-central-1")),
    ]);
    let transport = SpeechRequestCapture {
        request: Mutex::new(None),
    };
    let operations = ProviderSpeechOperations {
        task_deadline: Duration::from_secs(600),
        transport: &transport,
        settings: &Settings::default(),
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: Some(&SigningCredentials),
    };
    let mut eleven = eleven_operation(&ElevenLabsSpeechConfig);
    eleven.litellm_params.remove("api_key");
    operations.execute(eleven).await.unwrap();
    let speech = transport.request.lock().unwrap().take().unwrap();
    assert_eq!(speech.headers.get("xi-api-key").unwrap(), "managed");
    assert_eq!(speech.url.host_str(), Some("voice.test"));
    operations.execute(polly_operation()).await.unwrap();
    let signed = transport.request.lock().unwrap().take().unwrap();
    let auth = signed.headers.get("authorization").unwrap();
    assert!(
        auth.to_str()
            .unwrap()
            .contains("/eu-central-1/polly/aws4_request")
    );
    assert_eq!(
        *reader.reads.lock().unwrap(),
        [key, base, AWS_REGION_NAME, AWS_REGION]
    );
}

#[test]
fn live_failure_names_only_reads() {
    let call = CallValues {
        api_base: Some("private-base"),
        ..EMPTY
    };
    let error = SecretLookupError::UnsupportedOidcProvider;
    let message = AudioProvider::Deepgram.lookup_failure(&call, &error);
    assert_eq!(
        message,
        format!("reading {API_KEY_VARIABLE} failed: {error}")
    );
}

#[rstest]
#[case::kwargs(r#"{"aws_region_name":"eu-west-1"}"#, "{}", "eu-west-1")]
#[case::optional(
    r#"{"aws_region_name":""}"#,
    r#"{"aws_region_name":"eu-north-1"}"#,
    "eu-north-1"
)]
#[tokio::test]
async fn live_explicit_polly_region(
    #[case] kwargs: &str,
    #[case] optional: &str,
    #[case] region: &str,
) {
    let reader = Arc::new(RecordingReader::default());
    let transport = SpeechRequestCapture {
        request: Mutex::new(None),
    };
    let operations = ProviderSpeechOperations {
        task_deadline: Duration::from_secs(600),
        transport: &transport,
        settings: &Settings::default(),
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: Some(&SigningCredentials),
    };
    let mut polly = polly_operation();
    polly.kwargs = object(kwargs);
    polly.optional_params = object(optional);
    operations.execute(polly).await.unwrap();
    let signed = transport.request.lock().unwrap().take().unwrap();
    let auth = signed.headers.get("authorization").unwrap();
    assert!(
        auth.to_str()
            .unwrap()
            .contains(&format!("/{region}/polly/aws4_request"))
    );
    assert!(reader.reads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn live_blank_and_boolean_answers() {
    let [key, base] = ELEVENLABS;
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend([
        (key.to_owned(), String::new()),
        (base.to_owned(), String::from("False")),
    ]);
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    let answers = provider_answers(AudioProvider::ElevenLabsSpeech, &EMPTY, &secrets)
        .await
        .unwrap();
    assert!(answers.is_empty());
    assert_eq!(*reader.reads.lock().unwrap(), [key, base]);
}

#[tokio::test]
async fn live_settings_stop_speech_read() {
    let reader = Arc::new(RecordingReader::default());
    let transport = SpeechRequestCapture {
        request: Mutex::new(None),
    };
    let config = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    }
    .load("litellm_settings: {openai_key: configured}")
    .unwrap();
    let operations = ProviderSpeechOperations {
        task_deadline: Duration::from_secs(600),
        transport: &transport,
        settings: &config.sections.speech_call,
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: None,
    };
    let mut eleven = eleven_operation(&ElevenLabsSpeechConfig);
    eleven.litellm_params.remove("api_key");
    eleven.api_base = Some(String::from("https://voice.test"));
    operations.execute(eleven).await.unwrap();
    let speech = transport.request.lock().unwrap().take().unwrap();
    assert_eq!(speech.headers.get("xi-api-key").unwrap(), "configured");
    assert!(reader.reads.lock().unwrap().is_empty());
}
