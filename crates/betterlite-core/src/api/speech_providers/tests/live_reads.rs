use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_config::sections::speech_call::Settings;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::openai_base_config::Object;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_sigv4::credentials::Credentials;
use rstest::rstest;
use secrecy::SecretString;
use tokio::sync::Mutex as AsyncMutex;

use super::super::elevenlabs::ElevenLabsSpeechConfig;
use super::super::live_reads::{AudioProvider, CallValues, provider_answers};
use super::super::operations::ProviderSpeechOperations;
use super::{SpeechRequestCapture, eleven_operation};
use crate::api::polly::speech::credentials::{CredentialResolver, CredentialSources};
use crate::api::polly::speech::error::SpeechError;
use crate::api::speech_call::operations::SpeechOperations as _;

const ELEVENLABS_CHAIN: [&str; 2] = ["ELEVENLABS_API_KEY", "ELEVENLABS_API_BASE"];
const NOTHING: [&str; 0] = [];

fn reader(answers: &[(&str, &str)]) -> Arc<RecordingReader> {
    let recording = Arc::new(RecordingReader::default());
    for (name, value) in answers {
        let mut held = recording.answers.lock().unwrap();
        held.insert((*name).to_owned(), (*value).to_owned());
    }
    recording
}

// the reader answers the hosted names, every name when hosted is None, and the live map the rest
fn secrets(
    recording: &Arc<RecordingReader>,
    hosted: Option<&[&str]>,
    map: &[(&str, &str)],
) -> LiveSecrets {
    let environment = map
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect::<BTreeMap<_, _>>();
    let names = hosted.map(|list| list.iter().map(|name| (*name).to_owned()).collect());
    live_with_reader(
        Arc::clone(recording),
        names,
        Arc::new(AsyncMutex::new(environment)),
    )
}

fn reads(recording: &RecordingReader) -> Vec<String> {
    recording.reads.lock().unwrap().clone()
}

fn capture() -> SpeechRequestCapture {
    SpeechRequestCapture {
        request: Mutex::new(None),
    }
}

#[rstest]
#[case::speech_with_nothing_set(AudioProvider::ElevenLabsSpeech, None, None, &ELEVENLABS_CHAIN)]
#[case::speech_with_a_call_base(AudioProvider::ElevenLabsSpeech, None, Some("https://call.test"), &["ELEVENLABS_API_KEY"])]
#[case::speech_with_an_empty_base(AudioProvider::ElevenLabsSpeech, Some("call-key"), Some(""), &["ELEVENLABS_API_BASE"])]
#[case::an_empty_key_is_unset(AudioProvider::ElevenLabsSpeech, Some(""), Some("https://call.test"), &["ELEVENLABS_API_KEY"])]
#[case::transcription_with_nothing_set(AudioProvider::ElevenLabsTranscription, None, None, &ELEVENLABS_CHAIN)]
#[case::transcription_with_an_empty_base(AudioProvider::ElevenLabsTranscription, None, Some(""), &["ELEVENLABS_API_KEY"])]
#[case::deepgram_with_nothing_set(AudioProvider::Deepgram, None, None, &["DEEPGRAM_API_KEY", "DEEPGRAM_API_BASE"])]
#[case::deepgram_with_an_empty_base(AudioProvider::Deepgram, None, Some(""), &["DEEPGRAM_API_KEY"])]
#[case::deepgram_with_a_call_key(AudioProvider::Deepgram, Some("call-key"), None, &["DEEPGRAM_API_BASE"])]
#[case::soniox_with_nothing_set(AudioProvider::Soniox, None, None, &["SONIOX_API_KEY", "SONIOX_API_BASE"])]
#[case::soniox_with_an_empty_base(AudioProvider::Soniox, Some("call-key"), Some(""), &["SONIOX_API_BASE"])]
#[case::soniox_with_both_set(AudioProvider::Soniox, Some("call-key"), Some("https://call.test"), &NOTHING)]
#[case::polly_without_a_region(AudioProvider::AwsPolly, None, None, &["AWS_REGION_NAME", "AWS_REGION"])]
#[tokio::test]
async fn live_reads_follow_each_chain(
    #[case] provider: AudioProvider,
    #[case] key: Option<&str>,
    #[case] base: Option<&str>,
    #[case] expected: &[&str],
) {
    let recording = reader(&[]);
    let call_key = key.map(SecretString::from);
    let call = CallValues {
        api_key: call_key.as_ref(),
        api_base: base,
        settings_keys: [None, None],
        explicit_region: false,
    };
    let answers = provider_answers(provider, &call, &secrets(&recording, None, &[]))
        .await
        .unwrap();
    assert_eq!(reads(&recording), expected);
    assert!(answers.is_empty());
}

#[rstest]
#[case::the_api_key_setting([Some("global-key"), None], &["ELEVENLABS_API_BASE"])]
#[case::the_openai_key_setting([None, Some("openai-key")], &["ELEVENLABS_API_BASE"])]
#[case::empty_settings_keys([Some(""), Some("")], &ELEVENLABS_CHAIN)]
#[tokio::test]
async fn live_a_settings_key_stops_the_elevenlabs_speech_chain(
    #[case] settings: [Option<&str>; 2],
    #[case] expected: &[&str],
) {
    let recording = reader(&[]);
    let [api_key, openai_key] = settings.map(|text| text.map(SecretString::from));
    let call = CallValues {
        api_key: None,
        api_base: None,
        settings_keys: [api_key.as_ref(), openai_key.as_ref()],
        explicit_region: false,
    };
    let live = secrets(&recording, None, &[]);
    provider_answers(AudioProvider::ElevenLabsSpeech, &call, &live)
        .await
        .unwrap();
    assert_eq!(reads(&recording), expected);
}

#[tokio::test]
async fn live_polly_with_an_explicit_region_reads_nothing() {
    let recording = reader(&[("AWS_REGION", "eu-west-1")]);
    let call = CallValues {
        api_key: None,
        api_base: None,
        settings_keys: [None, None],
        explicit_region: true,
    };
    let live = secrets(&recording, None, &[]);
    let answers = provider_answers(AudioProvider::AwsPolly, &call, &live)
        .await
        .unwrap();
    assert!(reads(&recording).is_empty());
    assert!(answers.is_empty());
}

#[tokio::test]
async fn live_polly_keeps_an_empty_region_and_drops_a_boolean() {
    let recording = reader(&[("AWS_REGION_NAME", ""), ("AWS_REGION", "True")]);
    let live = secrets(&recording, None, &[]);
    let call = CallValues {
        api_key: None,
        api_base: None,
        settings_keys: [None, None],
        explicit_region: false,
    };
    let answers = provider_answers(AudioProvider::AwsPolly, &call, &live)
        .await
        .unwrap();
    assert_eq!(reads(&recording), ["AWS_REGION_NAME", "AWS_REGION"]);
    assert_eq!(
        answers,
        BTreeMap::from([(String::from("AWS_REGION_NAME"), String::new())])
    );
}

#[tokio::test]
async fn live_a_hosted_key_comes_from_the_reader_and_the_base_from_the_live_map() {
    let recording = reader(&[("ELEVENLABS_API_KEY", "vault-key")]);
    let map = [
        ("ELEVENLABS_API_KEY", "map-key"),
        ("ELEVENLABS_API_BASE", "https://map.test"),
    ];
    let live = secrets(&recording, Some(["ELEVENLABS_API_KEY"].as_slice()), &map);
    let call = CallValues {
        api_key: None,
        api_base: None,
        settings_keys: [None, None],
        explicit_region: false,
    };
    let answers = provider_answers(AudioProvider::ElevenLabsSpeech, &call, &live)
        .await
        .unwrap();
    assert_eq!(reads(&recording), ["ELEVENLABS_API_KEY"]);
    let expected = [
        ("ELEVENLABS_API_BASE", "https://map.test"),
        ("ELEVENLABS_API_KEY", "vault-key"),
    ];
    let wanted: BTreeMap<String, String> = expected
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    assert_eq!(answers, wanted);
}

#[tokio::test]
async fn live_a_changed_answer_reaches_the_next_call() {
    let recording = reader(&[("DEEPGRAM_API_KEY", "first-key")]);
    let live = secrets(&recording, None, &[]);
    let call = CallValues {
        api_key: None,
        api_base: Some("https://call.test"),
        settings_keys: [None, None],
        explicit_region: false,
    };
    let first = provider_answers(AudioProvider::Deepgram, &call, &live)
        .await
        .unwrap();
    recording
        .answers
        .lock()
        .unwrap()
        .insert(String::from("DEEPGRAM_API_KEY"), String::from("second-key"));
    let second = provider_answers(AudioProvider::Deepgram, &call, &live)
        .await
        .unwrap();
    assert_eq!(
        first.get("DEEPGRAM_API_KEY").map(String::as_str),
        Some("first-key")
    );
    assert_eq!(
        second.get("DEEPGRAM_API_KEY").map(String::as_str),
        Some("second-key")
    );
}

#[tokio::test]
async fn live_an_elevenlabs_speech_with_no_key_sends_the_reader_key() {
    let transport = capture();
    let settings = Settings::default();
    let recording = reader(&[("ELEVENLABS_API_KEY", "reader-key")]);
    let live = secrets(&recording, None, &[]);
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &settings,
        secrets: &live,
        credentials: None,
    };
    let config = ElevenLabsSpeechConfig;
    let mut operation = eleven_operation(&config);
    operation.litellm_params.remove("api_key");
    operations.execute(operation).await.unwrap();
    let request = transport.request.lock().unwrap().take().unwrap();
    assert_eq!(request.headers.get("xi-api-key").unwrap(), "reader-key");
}

struct StaticResolver;

#[async_trait]
impl CredentialResolver for StaticResolver {
    async fn resolve(&self, _sources: &CredentialSources<'_>) -> Result<Credentials, SpeechError> {
        Ok(Credentials {
            access_key_id: SecretString::from("AKIDEXAMPLE"),
            secret_access_key: SecretString::from("example-secret"),
            session_token: None,
        })
    }
}

#[tokio::test]
async fn live_a_polly_speech_signs_for_the_region_only_the_reader_answers() {
    let transport = capture();
    let settings = Settings::default();
    let recording = reader(&[("AWS_REGION", "eu-central-1")]);
    let live = secrets(&recording, None, &[]);
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &settings,
        secrets: &live,
        credentials: Some(&StaticResolver),
    };
    let config = ElevenLabsSpeechConfig;
    let mut operation = eleven_operation(&config);
    operation.provider = String::from("aws_polly");
    operation.voice = Some(SpeechVoice::Name(String::from("Joanna")));
    operation.optional_params = Object::new();
    operation.litellm_params = Object::new();
    operation.extra_headers = None;
    operations.execute(operation).await.unwrap();
    let request = transport.request.lock().unwrap().take().unwrap();
    let authorization = request
        .headers
        .get("authorization")
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        authorization.contains("/eu-central-1/polly/aws4_request"),
        "{authorization}"
    );
}
