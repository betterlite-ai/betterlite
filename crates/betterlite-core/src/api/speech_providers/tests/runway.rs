use std::collections::{BTreeMap, VecDeque};
use std::future::{Future, ready};
use std::sync::{Arc, Mutex};

use betterlite_config::sections::speech_call::Settings;
use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::files::records::BinaryContent;
use betterlite_openai::files::transport::StreamReply;
use betterlite_openai::openai_base_config::Object;
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_secret_managers::secret_lookup::live::fake::RecordingReader;
use futures_util::StreamExt as _;
use futures_util::stream;
use http::HeaderMap;
use http::header::{CONTENT_TYPE, HeaderValue};
use rstest::rstest;
use url::Url;

use super::super::operations::ProviderSpeechOperations;
use super::super::runway_config::RunwaySpeechMapping;
use super::{call_params, eleven_operation, object, options, reader, reads, secrets, sent_text};
use crate::api::runway::tasks::poll::TaskTransport;
use crate::api::runway::video_lifecycle::artifact::ArtifactTransport;
use crate::api::speech_call::error::SpeechCallError;
use crate::api::speech_call::operations::{SpeechConfigOperation as _, SpeechOperations as _};

const CREATED: &str = r#"{"id":"task-1","status":"PENDING"}"#;
const RUNNING: &str = r#"{"id":"task-1","status":"RUNNING"}"#;
const SUCCEEDED: &str =
    r#"{"id":"task-1","status":"SUCCEEDED","output":["https://cdn.runway.example/audio.mp3"]}"#;
const FAILED: &str =
    r#"{"id":"task-1","status":"FAILED","failure":"voice unavailable","failureCode":"INPUT"}"#;
const POLL_URL: &str = "https://api.dev.runwayml.com/v1/tasks/task-1";

struct Sent {
    url: String,
    headers: HeaderMap,
    body: Option<Object>,
}

// Runway's three calls: the task submission, the polls answered in order, and the audio download
struct RunwayScript {
    polls: Mutex<VecDeque<&'static str>>,
    sent: Mutex<Vec<Sent>>,
}

impl RunwayScript {
    fn record(&self, url: &Url, headers: &HeaderMap, body: Option<Object>) {
        self.sent.lock().unwrap().push(Sent {
            url: url.to_string(),
            headers: headers.clone(),
            body,
        });
    }
}

fn upstream_reply(content_type: &'static str, body: &[u8]) -> UpstreamResponse {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    UpstreamResponse {
        status: 200,
        headers,
        body: body.to_vec(),
    }
}

impl SpeechTransport for RunwayScript {
    fn send(
        &self,
        request: OutboundRequest,
    ) -> impl Future<Output = Result<StreamReply, TransportError>> + Send {
        let body = if let RequestBody::Json(bytes) = &request.body {
            serde_json::from_slice(bytes).ok()
        } else {
            None
        };
        self.record(&request.url, &request.headers, body);
        let reply = upstream_reply("application/json", CREATED.as_bytes());
        ready(Ok(StreamReply {
            status: reply.status,
            headers: reply.headers,
            body: stream::iter([Ok::<Vec<u8>, HttpError>(reply.body)]).boxed(),
        }))
    }
}

impl TaskTransport for RunwayScript {
    fn get(
        &self,
        url: Url,
        headers: HeaderMap,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        self.record(&url, &headers, None);
        let next = self.polls.lock().unwrap().pop_front().unwrap();
        ready(Ok(upstream_reply("application/json", next.as_bytes())))
    }
}

impl ArtifactTransport for RunwayScript {
    fn fetch(
        &self,
        request: OutboundRequest,
        _max_bytes: usize,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        self.record(&request.url, &request.headers, None);
        ready(Ok(upstream_reply("audio/mpeg", b"runway-audio")))
    }
}

// the RunwayML call as speech() hands it on, run over the script, the reader's answers and default settings
async fn runway_call(
    polls: &[&'static str],
    recording: &Arc<RecordingReader>,
    base: Option<&str>,
    key: Option<&str>,
) -> (Result<BinaryContent, SpeechCallError>, Vec<Sent>) {
    let script = RunwayScript {
        polls: Mutex::new(polls.iter().copied().collect()),
        sent: Mutex::new(Vec::new()),
    };
    let live = secrets(recording, None, &[]);
    let settings = Settings::default();
    let operations = ProviderSpeechOperations {
        transport: &script,
        settings: &settings,
        secrets: &live,
        environment: &BTreeMap::new(),
        credentials: None,
    };
    let config = RunwaySpeechMapping;
    let voice = SpeechVoice::Name(String::from("alloy"));
    let (mapped_voice, mapped_params) = config.map_openai_params(
        "eleven_multilingual_v2",
        object("{}"),
        &options(Some(voice), "{}"),
    );
    let mut operation = eleven_operation(&config);
    operation.provider = String::from("runwayml");
    operation.config_tag = Some(TextToSpeechConfigTag::RunwayML);
    operation.voice = mapped_voice;
    operation.optional_params = mapped_params;
    operation.litellm_params = call_params(base, key);
    let answer = operations.execute(operation).await;
    (answer, script.sent.into_inner().unwrap())
}

fn header_values<'map>(headers: &'map HeaderMap, names: &[&str]) -> Vec<Option<&'map str>> {
    names
        .iter()
        .map(|name| headers.get(*name).map(|value| value.to_str().unwrap()))
        .collect()
}

#[tokio::test(start_paused = true)]
async fn speech_runway_creates_the_task_polls_until_succeeded_and_answers_the_downloaded_bytes() {
    let recording = reader(&[]);
    let base = Some("https://runway.example/");
    let (answer, sent) =
        runway_call(&[RUNNING, SUCCEEDED], &recording, base, Some("call-key")).await;
    let audio = answer.unwrap();
    assert_eq!(audio.status, 200);
    assert_eq!(audio.body, b"runway-audio");
    let urls: Vec<&str> = sent.iter().map(|call| call.url.as_str()).collect();
    let download = "https://cdn.runway.example/audio.mp3";
    let submit = "https://runway.example/v1/text_to_speech";
    assert_eq!(urls, [submit, POLL_URL, POLL_URL, download]);
    let names = ["authorization", "x-runway-version", "x-request-id"];
    let auth = [Some("Bearer call-key"), Some("2024-11-06")];
    assert_eq!(
        header_values(&sent[0].headers, &names),
        [auth[0], auth[1], Some("speech-test")]
    );
    assert_eq!(
        header_values(&sent[1].headers, &names),
        [auth[0], auth[1], None]
    );
    let body = sent[0].body.as_ref().unwrap();
    assert_eq!(sent_text(body, &["model"]), Some("eleven_multilingual_v2"));
    assert_eq!(sent_text(body, &["promptText"]), Some("hello"));
    assert_eq!(sent_text(body, &["voice", "type"]), Some("runway-preset"));
    assert_eq!(sent_text(body, &["voice", "presetId"]), Some("Maya"));
    assert!(reads(&recording).is_empty());
}

#[tokio::test(start_paused = true)]
async fn speech_runway_failed_task_answers_the_runway_error() {
    let recording = reader(&[]);
    let base = Some("https://runway.example");
    let (answer, sent) = runway_call(&[RUNNING, FAILED], &recording, base, Some("call-key")).await;
    let failure = answer.unwrap_err();
    let SpeechCallError::Sdk { class, message } = failure else {
        panic!("a FAILED task is LiteLLM's ValueError, got {failure:?}");
    };
    assert_eq!(class, "ValueError");
    assert_eq!(
        message,
        "RunwayML TTS failed: voice unavailable (code: INPUT)"
    );
    assert_eq!(sent.len(), 3);
}

#[rstest]
#[case::the_secret_first(
    &[("RUNWAYML_API_SECRET", "secret-key"), ("RUNWAYML_API_KEY", "plain-key")],
    Some("https://runway.example"),
    &["RUNWAYML_API_SECRET"],
    "Bearer secret-key",
    "https://runway.example/v1/text_to_speech"
)]
#[case::the_key_past_an_unset_secret(
    &[("RUNWAYML_API_KEY", "plain-key")],
    Some("https://runway.example"),
    &["RUNWAYML_API_SECRET", "RUNWAYML_API_KEY"],
    "Bearer plain-key",
    "https://runway.example/v1/text_to_speech"
)]
#[case::the_base_before_the_key(
    &[("RUNWAYML_API_BASE", "https://base.runway.example"), ("RUNWAYML_API_SECRET", "secret-key")],
    None,
    &["RUNWAYML_API_BASE", "RUNWAYML_API_SECRET"],
    "Bearer secret-key",
    "https://base.runway.example/v1/text_to_speech"
)]
#[tokio::test(start_paused = true)]
async fn speech_runway_without_a_key_asks_for_runwayml_api_secret_then_runwayml_api_key(
    #[case] answers: &[(&str, &str)],
    #[case] base: Option<&str>,
    #[case] expected: &[&str],
    #[case] bearer: &str,
    #[case] url: &str,
) {
    let recording = reader(answers);
    let (answer, sent) = runway_call(&[SUCCEEDED], &recording, base, None).await;
    answer.unwrap();
    assert_eq!(reads(&recording), expected);
    assert_eq!(sent[0].url, url);
    assert_eq!(
        header_values(&sent[0].headers, &["authorization"]),
        [Some(bearer)]
    );
}

#[tokio::test]
async fn speech_runway_with_no_key_anywhere_asks_both_names_again_and_raises_the_value_error() {
    let recording = reader(&[]);
    let base = Some("https://runway.example");
    let (answer, sent) = runway_call(&[], &recording, base, None).await;
    let failure = answer.unwrap_err();
    let SpeechCallError::Sdk { class, message } = failure else {
        panic!("a missing Runway key is LiteLLM's ValueError, got {failure:?}");
    };
    assert_eq!(class, "ValueError");
    assert_eq!(
        message,
        "RUNWAYML_API_SECRET or RUNWAYML_API_KEY is not set"
    );
    let both = ["RUNWAYML_API_SECRET", "RUNWAYML_API_KEY"];
    assert_eq!(reads(&recording), [both, both].concat());
    assert!(sent.is_empty());
}
