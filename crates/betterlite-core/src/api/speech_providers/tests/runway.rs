#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Ready, ready};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::speech_call::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag::RunwayML;
use betterlite_error::envelope::WireField;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse, base_builder};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve, serve_each};
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_openai::files::transport::StreamReply;
use betterlite_openai::speech::result::SpeechTransport;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::live::fake::{RecordingReader, live_with_reader};
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::ManagerSecretReader;
use betterlite_secret_managers::secret_read_dispatch::protocols::ReaderFuture;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::future::join;
use http::{HeaderMap, Method};
use rstest::rstest;
use secrecy::SecretString;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};
use url::Url;

use super::live_reads::http::Store;
use super::providers::{
    assert_submission_error, client, globals, managed_key, mapped_call, submission_timeout,
};
use super::{ProviderSpeechOperations, SpeechProviderConfigs, SpeechRequestCapture, object};
use crate::api::runway::speech::response::task_limits;
use crate::api::runway::tasks::poll::TaskTransport;
use crate::api::runway::video_lifecycle::artifact::ArtifactTransport;
use crate::api::speech_call::error::{SpeechCallError, SpeechFailure};
use crate::api::speech_call::operations::SpeechOperations as _;
use crate::api::speech_call_plan::error::AspeechError;
use crate::api::speech_providers::operations::SpeechClients;

const BASE: &str = "RUNWAYML_API_BASE";
const SECRET: &str = "RUNWAYML_API_SECRET";
const KEY: &str = "RUNWAYML_API_KEY";
const CREATE: &str = r#"{"id":"job-1","status":"PENDING"}"#;

struct LocalRunway {
    http: ProxiedClient,
    base: String,
}

impl SpeechTransport for LocalRunway {
    async fn send(&self, request: OutboundRequest) -> Result<StreamReply, TransportError> {
        let reply = SpeechTransport::send(&self.clients(), request).await?;
        // Polls and artifacts must still work when the submission pool is closed.
        if let Some(client) = self.http.deployments.get("voice") {
            client.tracker.close();
        }
        Ok(reply)
    }
}

impl LocalRunway {
    fn clients(&self) -> SpeechClients<'_, impl Fn() -> Ready<Option<ProxiedClient>>> {
        SpeechClients {
            shared: &self.http,
            tasks: &self.http,
            shared_poll: None,
            deployment: Some("voice"),
            httpx: false,
            runway_versions: &[],
            fresh: || ready(None),
        }
    }
}

impl TaskTransport for LocalRunway {
    async fn get(&self, url: Url, headers: HeaderMap) -> Result<UpstreamResponse, TransportError> {
        // LiteLLM polls the fixed Runway host even when api_base points to our fixture.
        assert_eq!(url.as_str(), "https://api.dev.runwayml.com/v1/tasks/job-1");
        let local = Url::parse(&self.base).unwrap().join(url.path()).unwrap();
        TaskTransport::get(&self.clients(), local, headers).await
    }
}

impl ArtifactTransport for LocalRunway {
    async fn fetch(
        &self,
        request: OutboundRequest,
        max_bytes: usize,
    ) -> Result<UpstreamResponse, TransportError> {
        assert!(request.headers.is_empty());
        assert_eq!(request.deadline, Duration::from_mins(100));
        self.clients().fetch(request, max_bytes).await
    }
}

fn local_transport(server: &Serving<Vec<Request>>) -> LocalRunway {
    LocalRunway {
        http: task_client("{}"),
        base: format!("http://{}", server.address),
    }
}

fn local_servers() -> (Serving, Serving<Vec<Request>>) {
    let audio = serve(
        reply("200 OK", &[("content-type", "audio/mpeg")], "ID3-audio"),
        Duration::ZERO,
    )
    .unwrap();
    let done = format!(
        r#"{{"status":"SUCCEEDED","output":["http://{}/clip.mp3"]}}"#,
        audio.address
    );
    let server = serve_each(vec![
        reply("200 OK", &[], CREATE),
        reply("200 OK", &[], r#"{"status":"RUNNING"}"#),
        reply("307 Temporary Redirect", &[("location", "/finished")], ""),
        reply("200 OK", &[], &done),
    ])
    .unwrap();
    (audio, server)
}

#[tokio::test]
async fn speech_polls_and_downloads() {
    let (audio, server) = local_servers();
    let mut shared = task_client("{}");
    shared.deployments = Arc::new(BTreeMap::from([(String::from("voice"), client())]));
    let transport = LocalRunway {
        http: shared,
        base: format!("http://{}", server.address),
    };
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(
        &configs,
        RunwayML,
        Some(SpeechVoice::Name(String::from("echo"))),
        r#"{"speed":1.5,"response_format":"wav"}"#,
    );
    call.api_base = Some(format!("{}/custom/", transport.base));
    // The second poll follows a two-second pause, beyond the submission deadline.
    call.timeout_seconds = 1.0_f64;
    call.extra_headers = Some(object(
        r#"{"x-request-id":"speech-test","X-Runway-Version":"2028-04-04"}"#,
    ));
    call.api_key = Some(SecretString::from("given"));
    let reader = Arc::new(RecordingReader::default());
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &Settings::default(),
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: None,
    };
    let answer = operations.execute(call).await.unwrap();
    assert_eq!(answer.status, 200);
    assert_eq!(answer.headers["content-type"], "audio/mpeg");
    assert_eq!(answer.body, b"ID3-audio");
    assert!(reader.reads.lock().unwrap().is_empty());
    assert_requests(&server.finish().unwrap());
    assert_download(&audio.finish().unwrap());
}

fn assert_download(download: &Request) {
    assert_eq!(download.line, "GET /clip.mp3 HTTP/1.1");
    assert!(!download.head.contains("authorization:"));
    assert!(!download.head.contains("x-runway-version:"));
}

fn assert_requests(requests: &[Request]) {
    let [create, running, redirected, done] = requests else {
        panic!("expected a create, two polls and a redirect")
    };
    assert_eq!(create.line, "POST /custom/v1/text_to_speech HTTP/1.1");
    assert!(create.head.contains("authorization: Bearer given"));
    assert!(create.head.contains("x-runway-version: 2028-04-04"));
    assert!(create.head.contains("content-type: application/json"));
    assert!(create.head.contains("x-request-id: speech-test"));
    assert_eq!(
        object(&create.body),
        object(
            r#"{"model":"eleven_multilingual_v2","promptText":"hello","voice":{"type":"runway-preset","presetId":"James"}}"#
        )
    );
    assert_eq!(running.line, "GET /v1/tasks/job-1 HTTP/1.1");
    assert_eq!(redirected.line, running.line);
    assert_eq!(done.line, "GET /finished HTTP/1.1");
    assert!(done.head.contains("authorization: Bearer given"));
    assert!(running.head.contains("authorization: Bearer given"));
    assert!(done.head.contains("x-runway-version: 2028-04-04"));
    assert!(!running.head.contains("x-request-id:"));
    assert!(!done.head.contains("content-type:"));
}

#[rstest]
#[case::failed(
    r#"{"status":"FAILED","failure":"denied","failureCode":"bad_input"}"#,
    "RunwayML TTS failed: denied (code: bad_input)"
)]
#[case::cancelled(r#"{"status":"CANCELLED"}"#, "RunwayML TTS was cancelled")]
#[case::unknown(r#"{"status":"other"}"#, "Unknown RunwayML task status: OTHER")]
#[case::empty(
    r#"{"status":"SUCCEEDED"}"#,
    "RunwayML TTS response missing audio URL in output"
)]
#[tokio::test]
async fn speech_failed_task(#[case] poll: &str, #[case] message: &str) {
    let server = serve_each(vec![
        reply("200 OK", &[], CREATE),
        reply("200 OK", &[], poll),
    ])
    .unwrap();
    let transport = local_transport(&server);
    let configs = SpeechProviderConfigs::default();
    let voice = SpeechVoice::Options(object(r#"{"type":"special","id":"original"}"#));
    let call = mapped_call(&configs, RunwayML, Some(voice), "{}");
    let reader = Arc::new(RecordingReader::default());
    reader.answers.lock().unwrap().extend([
        (BASE.to_owned(), transport.base.clone()),
        (SECRET.to_owned(), String::new()),
        (KEY.to_owned(), String::from("fallback")),
    ]);
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &Settings::default(),
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechCallError::Sdk {
            class: "ValueError",
            ..
        }
    ));
    assert_eq!(error.to_string(), message);
    assert_eq!(*reader.reads.lock().unwrap(), [BASE, SECRET, KEY]);
    let requests = server.finish().unwrap();
    assert!(requests[0].head.contains("authorization: Bearer fallback"));
    assert!(requests[0].body.contains("original"));
    assert!(requests[1].head.contains("authorization: Bearer fallback"));
}

#[tokio::test]
async fn speech_secret_stops_lookup() {
    let configs = SpeechProviderConfigs::default();
    let call = mapped_call(&configs, RunwayML, None, "{}");
    let reader = Arc::new(RecordingReader::default());
    reader
        .answers
        .lock()
        .unwrap()
        .insert(SECRET.to_owned(), String::from("first"));
    let capture = SpeechRequestCapture {
        request: Mutex::default(),
    };
    let secrets = live_with_reader(Arc::clone(&reader), None, Arc::default());
    secrets.environment.lock().await.insert(
        String::from("RUNWAYML_DEFAULT_API_VERSION"),
        String::from("2030-01-01"),
    );
    let operations = ProviderSpeechOperations {
        transport: &capture,
        settings: &Settings::default(),
        secrets: &secrets,
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechCallError::Provider { status: 200, .. }
    ));
    assert_eq!(*reader.reads.lock().unwrap(), [BASE, SECRET]);
    let sent = capture.request.lock().unwrap().take().unwrap();
    assert_eq!(
        sent.url.as_str(),
        "https://api.dev.runwayml.com/v1/text_to_speech"
    );
    assert_eq!(sent.headers["authorization"], "Bearer first");
    assert_eq!(sent.headers["x-runway-version"], "2030-01-01");
}

#[tokio::test]
async fn speech_no_key() {
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, RunwayML, None, "{}");
    call.api_base = Some(String::from("http://127.0.0.1:9"));
    let reader = Arc::new(RecordingReader::default());
    let operations = ProviderSpeechOperations {
        transport: &client(),
        settings: &Settings::default(),
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechCallError::Sdk {
            class: "ValueError",
            ..
        }
    ));
    assert!(error.to_string().contains(SECRET));
    assert_eq!(*reader.reads.lock().unwrap(), [SECRET, KEY, SECRET, KEY]);
}

#[rstest]
#[case::global("{}", "global", "global.test")]
#[case::params(
    r#"{"api_base":"https://record.test","api_key":"record"}"#,
    "record",
    "record.test"
)]
#[tokio::test]
async fn speech_credential_precedence(#[case] params: &str, #[case] key: &str, #[case] host: &str) {
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, RunwayML, None, "{}");
    call.litellm_params = object(params);
    let reader = Arc::new(RecordingReader::default());
    let capture = SpeechRequestCapture {
        request: Mutex::default(),
    };
    let operations = ProviderSpeechOperations {
        transport: &capture,
        settings: &globals(),
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechCallError::Provider { status: 200, .. }
    ));
    assert!(reader.reads.lock().unwrap().is_empty());
    let sent = capture.request.lock().unwrap().take().unwrap();
    assert_eq!(sent.url.host_str(), Some(host));
    assert_eq!(sent.headers["authorization"], format!("Bearer {key}"));
}

#[tokio::test]
async fn speech_poll_budget() {
    let server = serve_each(vec![
        reply("200 OK", &[], CREATE),
        reply("200 OK", &[], r#"{"status":"THROTTLED"}"#),
    ])
    .unwrap();
    let transport = local_transport(&server);
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, RunwayML, None, "{}");
    call.api_base = Some(transport.base.clone());
    let secrets = live_with_reader(Arc::default(), None, Arc::default());
    secrets
        .environment
        .lock()
        .await
        .insert(String::from("RUNWAYML_POLLING_TIMEOUT"), String::from("1"));
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &globals(),
        secrets: &secrets,
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechCallError::Sdk {
            class: "TimeoutError",
            ..
        }
    ));
    let requests = server.finish().unwrap();
    assert_eq!(requests[1].line, "GET /v1/tasks/job-1 HTTP/1.1");
}

#[tokio::test]
async fn speech_requires_task_id() {
    let answer = reply("200 OK", &[], r#"{"status":"PENDING"}"#);
    let server = serve(answer, Duration::ZERO).unwrap();
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, RunwayML, None, "{}");
    call.api_base = Some(format!("http://{}", server.address));
    let reader = Arc::new(RecordingReader::default());
    let operations = ProviderSpeechOperations {
        transport: &client(),
        settings: &globals(),
        secrets: &live_with_reader(Arc::clone(&reader), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechCallError::Sdk {
            class: "ValueError",
            ..
        }
    ));
    assert!(error.to_string().contains("missing task ID"));
    let request = server.finish().unwrap();
    assert!(request.body.contains("Bernard"));
    assert!(reader.reads.lock().unwrap().is_empty());
}

struct LateSecret {
    reads: Mutex<Vec<String>>,
}

impl ManagerSecretReader for LateSecret {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            let mut reads = self.reads.lock().unwrap();
            reads.push(secret_name.to_owned());
            (reads.as_slice() == [SECRET, KEY, SECRET]).then(|| SecretString::from("late"))
        })
    }
}

#[tokio::test]
async fn speech_key_during_validation() {
    let secrets = live_with_reader(Arc::default(), None, Arc::default());
    let reader = Arc::new(LateSecret {
        reads: Mutex::default(),
    });
    let vault = SecretManagerClient::Vault(Arc::<LateSecret>::clone(&reader));
    Arc::make_mut(secrets.lookup.manager.write().unwrap().as_mut().unwrap()).client = vault;
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, RunwayML, None, "{}");
    call.api_base = Some(String::from("https://voice.test"));
    let capture = SpeechRequestCapture {
        request: Mutex::default(),
    };
    let operations = ProviderSpeechOperations {
        transport: &capture,
        settings: &Settings::default(),
        secrets: &secrets,
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechCallError::Provider { status: 200, .. }
    ));
    let sent = capture.request.lock().unwrap().take().unwrap();
    assert_eq!(sent.headers["authorization"], "Bearer late");
    assert_eq!(*reader.reads.lock().unwrap(), [SECRET, KEY, SECRET]);
}

async fn task_error(poll: Vec<u8>) -> SpeechCallError {
    let server = serve_each(vec![reply("200 OK", &[], CREATE), poll]).unwrap();
    let transport = local_transport(&server);
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, RunwayML, None, "{}");
    call.api_base = Some(transport.base.clone());
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &globals(),
        secrets: &live_with_reader(Arc::default(), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert_eq!(
        server.finish().unwrap()[1].line,
        "GET /v1/tasks/job-1 HTTP/1.1"
    );
    error
}

fn assert_task_error(error: SpeechCallError, status: u16, kind: &WireField) {
    assert!(matches!(error, SpeechCallError::Sdk { .. }));
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let raised = AspeechError::Raised {
        model: String::from("eleven_multilingual_v2"),
        provider: String::from("runwayml"),
        error,
    };
    let SpeechFailure::Mapped(class) = raised.exception(&redactor).unwrap().failure else {
        panic!("aspeech must map the raw task error")
    };
    let mapped = class.metadata();
    assert_eq!(mapped.status_code, status);
    assert_eq!(mapped.code, status.to_string());
    assert_eq!(&mapped.error_type, kind);
    assert_eq!(mapped.param, WireField::Null);
}

#[tokio::test]
async fn speech_failed_rate_limit() {
    let poll = reply(
        "200 OK",
        &[],
        r#"{"status":"FAILED","failure":"rate limit exceeded"}"#,
    );
    let error = task_error(poll).await;
    assert_task_error(
        error,
        429,
        &WireField::Text(String::from("throttling_error")),
    );
}

#[tokio::test]
async fn speech_poll_not_found() {
    let error = task_error(reply("404 Not Found", &[], "gone")).await;
    assert_task_error(error, 500, &WireField::Null);
}

#[rstest]
#[case::forbidden("403 Forbidden")]
#[case::missing("404 Not Found")]
#[tokio::test]
async fn speech_artifact_error(#[case] status: &str) {
    let audio = serve(reply(status, &[], "gone"), Duration::ZERO).unwrap();
    let done = format!(
        r#"{{"status":"SUCCEEDED","output":["http://{}/clip.mp3"]}}"#,
        audio.address
    );
    let error = task_error(reply("200 OK", &[], &done)).await;
    assert_eq!(audio.finish().unwrap().line, "GET /clip.mp3 HTTP/1.1");
    assert_task_error(error, 500, &WireField::Null);
}

#[rstest]
#[case::headers(false, 1)]
#[case::body(true, 1)]
#[case::retry_headers(false, 2)]
#[case::retry_body(true, 2)]
#[tokio::test]
async fn speech_post_timeout(#[case] partial: bool, #[case] attempts: usize) {
    submission_timeout(RunwayML, partial, attempts).await;
}

fn with_proxy(address: &str) -> ProxiedClient {
    let environment = BTreeMap::from([
        (String::from("ALL_PROXY"), format!("http://{address}")),
        (String::from("NO_PROXY"), String::from("127.0.0.1")),
    ]);
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &environment).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

async fn submit_speech<T>(transport: &T, url: Url) -> Result<StreamReply, TransportError>
where
    T: SpeechTransport,
{
    let request = OutboundRequest {
        method: Method::POST,
        url,
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Json(b"{}".to_vec()),
        deadline: Duration::from_secs(2),
    };
    transport.send(request).await
}

#[tokio::test]
async fn speech_retries_proxy_dns() {
    let proxy = serve(reply("200 OK", &[], CREATE), Duration::ZERO).unwrap();
    // A label over 63 bytes fails locally without relying on an external DNS server.
    let host = format!("{}.invalid", "p".repeat(64));
    let shared = with_proxy(&format!("{host}:{}", proxy.address.port()));
    let transport = SpeechClients {
        shared: &shared,
        tasks: &shared,
        shared_poll: None,
        deployment: Some("voice"),
        httpx: false,
        runway_versions: &[],
        fresh: || {
            let builder = base_builder().resolve(&host, proxy.address);
            ready(Some(
                ProxiedClient::build(builder, &shared.policy, shared.limits).unwrap(),
            ))
        },
    };
    let url = Url::parse("http://speech.test/v1/text_to_speech").unwrap();
    let response = submit_speech(&transport, url).await.unwrap();
    assert_eq!(response.status, 200);
    let sent = proxy.finish().unwrap();
    assert_eq!(
        sent.line,
        "POST http://speech.test/v1/text_to_speech HTTP/1.1"
    );
    assert_eq!(sent.body, "{}");
}

#[rstest]
#[case::http("http", false)]
#[case::https("https", false)]
#[case::redirect("http", true)]
#[tokio::test]
async fn speech_refused_proxy(#[case] scheme: &str, #[case] redirect: bool) {
    let proxy = RefusedPort::bind().unwrap();
    let target = format!("{scheme}://speech.test/v1/text_to_speech");
    let first = redirect.then(|| {
        let response = reply("307 Temporary Redirect", &[("location", &target)], "");
        serve(response, Duration::ZERO).unwrap()
    });
    let url = first.as_ref().map_or_else(
        || Url::parse(&target).unwrap(),
        |server| Url::parse(&format!("http://{}/submit", server.address)).unwrap(),
    );
    let mut shared = client();
    shared.deployments = Arc::new(BTreeMap::from([(
        String::from("voice"),
        with_proxy(&proxy.address.to_string()),
    )]));
    let transport = SpeechClients {
        shared: &shared,
        tasks: &shared,
        shared_poll: None,
        deployment: Some("voice"),
        httpx: false,
        runway_versions: &[],
        fresh: || -> Ready<Option<ProxiedClient>> {
            panic!("a refused proxy connection must not trigger a retry")
        },
    };
    let result = submit_speech(&transport, url).await;
    assert!(matches!(result, Err(TransportError::Connect(_))));
    if let Some(server) = first {
        assert_eq!(server.finish().unwrap().line, "POST /submit HTTP/1.1");
    }
}

#[tokio::test]
async fn speech_httpx_proxy_refusal() {
    let refused = RefusedPort::bind().unwrap();
    let proxy = serve(reply("200 OK", &[], CREATE), Duration::ZERO).unwrap();
    let initial = with_proxy(&refused.address.to_string());
    let transport = SpeechClients {
        shared: &initial,
        tasks: &initial,
        shared_poll: None,
        deployment: Some("voice"),
        httpx: true,
        runway_versions: &[],
        fresh: || ready(Some(with_proxy(&proxy.address.to_string()))),
    };
    let url = Url::parse("http://speech.test/v1/text_to_speech").unwrap();
    let response = submit_speech(&transport, url).await.unwrap();
    assert_eq!(response.status, 200);
    assert_eq!(
        proxy.finish().unwrap().line,
        "POST http://speech.test/v1/text_to_speech HTTP/1.1"
    );
}

#[tokio::test]
async fn speech_httpx_connect_rejection() {
    let proxy = serve(
        reply("407 Proxy Authentication Required", &[], ""),
        Duration::ZERO,
    )
    .unwrap();
    let initial = with_proxy(&proxy.address.to_string());
    let transport = SpeechClients {
        shared: &initial,
        tasks: &initial,
        shared_poll: None,
        deployment: Some("voice"),
        httpx: true,
        runway_versions: &[],
        fresh: || -> Ready<Option<ProxiedClient>> {
            panic!("a rejected CONNECT must end the submission")
        },
    };
    let url = Url::parse("https://speech.test/v1/text_to_speech").unwrap();
    let response = submit_speech(&transport, url).await;
    assert!(matches!(response, Err(TransportError::Connect(_))));
    assert_eq!(
        proxy.finish().unwrap().line,
        "CONNECT speech.test:443 HTTP/1.1"
    );
}

#[tokio::test]
async fn speech_retry_exhausted() {
    let refused = RefusedPort::bind().unwrap();
    let proxy = RefusedPort::bind().unwrap();
    let retry = Mutex::new(Some(client()));
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, RunwayML, None, "{}");
    call.api_base = Some(format!("http://{}", refused.address));
    let transport = SpeechClients {
        // The provider matches NO_PROXY, so the direct connection still permits one retry.
        shared: &with_proxy(&proxy.address.to_string()),
        tasks: &client(),
        shared_poll: None,
        deployment: Some("voice"),
        httpx: false,
        runway_versions: &[],
        fresh: || ready(Some(retry.lock().unwrap().take().expect("only one retry"))),
    };
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &globals(),
        secrets: &live_with_reader(Arc::default(), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert_submission_error(
        &error,
        "runwayml",
        500,
        &WireField::Text(String::from("internal_server_error")),
    );
    assert!(retry.lock().unwrap().is_none());
}

fn chunked_creation(extension: &str, trailers: &str) -> Vec<u8> {
    let (first, second) = CREATE.split_at_checked(10).unwrap();
    format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
         {:x}{extension}\r\n{first}\r\n{:x}{extension}\r\n{second}\r\n0\r\n{trailers}\r\n",
        first.len(),
        second.len()
    )
    .into_bytes()
}

#[rstest]
#[case::extension_limit(true, &chunked_creation(&format!(";{}", "x".repeat(9216)), ""))]
#[case::trailer_count(true, &chunked_creation("", &"X-Tag: a\r\n".repeat(101)))]
#[case::disconnect(false, b"")]
#[case::malformed(false, b"HTTP/1.1 200 OK\r\nno-colon\r\n\r\n")]
#[case::truncated(false, b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{")]
#[case::invalid_gzip(
    true,
    b"HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: 11\r\n\r\nplain bytes"
)]
#[tokio::test]
async fn speech_no_replay(#[case] httpx: bool, #[case] response: &[u8]) {
    let server = serve(response.to_vec(), Duration::ZERO).unwrap();
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, RunwayML, None, "{}");
    call.api_base = Some(format!("http://{}", server.address));
    let transport = SpeechClients {
        shared: &client(),
        tasks: &client(),
        shared_poll: None,
        deployment: Some("voice"),
        httpx,
        runway_versions: &[],
        fresh: || -> Ready<Option<ProxiedClient>> {
            panic!("the provider already received the submission")
        },
    };
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &globals(),
        secrets: &live_with_reader(Arc::default(), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert_eq!(
        server.finish().unwrap().line,
        "POST /v1/text_to_speech HTTP/1.1"
    );
    assert_submission_error(
        &error,
        "runwayml",
        500,
        &WireField::Text(String::from("internal_server_error")),
    );
}

#[rstest]
#[case::secret(SECRET)]
#[case::key(KEY)]
#[tokio::test]
async fn speech_uncached_vault(#[case] name: &str) {
    managed_key(RunwayML, Store::Vault, name).await;
}

#[rstest]
#[case::secret(SECRET)]
#[case::key(KEY)]
#[tokio::test]
async fn speech_uncached_cyberark(#[case] name: &str) {
    managed_key(RunwayML, Store::CyberArk, name).await;
}

fn configured_limits(yaml: &str) -> TransportLimits {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    let config = loader.load(yaml).unwrap();
    task_limits(config.sections.routing_timeouts.global).unwrap()
}

fn task_client(yaml: &str) -> ProxiedClient {
    let limits = configured_limits(yaml);
    ProxiedClient::build(base_builder(), &client().policy, limits).unwrap()
}

#[rstest]
#[case::default("{}", 600)]
#[case::explicit_default("litellm_settings: {request_timeout: 6000}", 6000)]
#[case::short("litellm_settings: {request_timeout: 3}", 3)]
#[test]
fn speech_task_limits(#[case] yaml: &str, #[case] seconds: u64) {
    let limits = configured_limits(yaml);
    assert_eq!(limits.read_timeout, Duration::from_secs(seconds));
    assert_eq!(limits.connect_timeout, Duration::from_secs(5));
}

#[rstest]
#[case::poll(true)]
#[case::artifact(false)]
#[tokio::test]
async fn speech_slow_get(#[case] poll: bool) {
    let slow = serve(reply("200 OK", &[], "slow"), Duration::from_millis(650)).unwrap();
    let mut answers = vec![reply("200 OK", &[], CREATE)];
    if !poll {
        let done = format!(
            r#"{{"status":"SUCCEEDED","output":["http://{}/content"]}}"#,
            slow.address
        );
        answers.push(reply("200 OK", &[], &done));
    }
    let server = serve_each(answers).unwrap();
    let mut transport = local_transport(&server);
    if poll {
        transport.base = format!("http://{}", slow.address);
    }
    transport.http = task_client("litellm_settings: {request_timeout: 0.2}");
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, RunwayML, None, "{}");
    call.api_base = Some(format!("http://{}", server.address));
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &globals(),
        secrets: &live_with_reader(Arc::default(), None, Arc::default()),
        credentials: None,
    };
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(
        error,
        SpeechCallError::Sdk {
            class: "APIConnectionError",
            ..
        }
    ));
    let path = if poll { "/v1/tasks/job-1" } else { "/content" };
    assert_eq!(slow.finish().unwrap().line, format!("GET {path} HTTP/1.1"));
    assert_eq!(server.finish().unwrap().len(), if poll { 1 } else { 2 });
}

const POLL: &str = "/v1/tasks/job-1";
const CLIP: &str = "/clip.mp3";

async fn paced_get(listener: &TcpListener, path: &str, body: &[u8], stall: bool) {
    let (mut socket, _address) = listener.accept().await.unwrap();
    let mut buffer = Vec::new();
    while !buffer.ends_with(b"\r\n\r\n") {
        assert!(buffer.len() < 8192);
        assert_ne!(socket.read_buf(&mut buffer).await.unwrap(), 0);
    }
    assert!(buffer.starts_with(format!("GET {path} HTTP/1.1\r\n").as_bytes()));
    let head = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await.unwrap();
    if stall {
        socket.write_all(b"x").await.unwrap();
        // Keep the body open until the client's idle timer closes its end of the connection.
        assert_eq!(socket.read(&mut [0_u8; 1]).await.unwrap(), 0);
        return;
    }
    // Four reads fit the idle budget separately but exceed it together.
    for chunk in body.chunks(body.len().div_ceil(4)) {
        sleep(Duration::from_millis(100)).await;
        socket.write_all(chunk).await.unwrap();
    }
}

#[rstest]
#[case::progress(None)]
#[case::stalled_poll(Some(POLL))]
#[case::stalled_download(Some(CLIP))]
#[tokio::test]
async fn speech_get_progress(#[case] stall: Option<&str>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let done = format!(r#"{{"status":"SUCCEEDED","output":["{base}{CLIP}"]}}"#);
    let serve_gets = async {
        paced_get(&listener, POLL, done.as_bytes(), stall == Some(POLL)).await;
        if stall != Some(POLL) {
            paced_get(&listener, CLIP, b"ID3-data", stall == Some(CLIP)).await;
        }
    };
    let transport = LocalRunway {
        http: task_client("litellm_settings: {request_timeout: 0.25}"),
        base,
    };
    let server = serve(reply("200 OK", &[], CREATE), Duration::ZERO).unwrap();
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, RunwayML, None, "{}");
    call.api_base = Some(format!("http://{}", server.address));
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &globals(),
        secrets: &live_with_reader(Arc::default(), None, Arc::default()),
        credentials: None,
    };
    let (result, ()) = timeout(
        Duration::from_secs(5),
        join(operations.execute(call), serve_gets),
    )
    .await
    .unwrap();
    assert!(server.finish().unwrap().line.starts_with("POST "));
    if stall.is_some() {
        assert_task_error(result.unwrap_err(), 500, &WireField::Null);
    } else {
        assert_eq!(result.unwrap().body, b"ID3-data");
    }
}
