use std::collections::BTreeMap;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;
use std::vec::IntoIter;

use async_trait::async_trait;
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Request, StatusCode};
use axum::response::Response;
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey, UserIdentity,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::types::{Config, LiteLlmParams, ModelDeployment, ModelInfo};
use betterlite_core::api::request_destination::RequestData;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_http::error::HttpError;
use betterlite_http_fixture::{reply::reply, request::read_request, server::serve};
use betterlite_models::call_helpers::headers::AdditionalHeaders;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::transcription_contract::TranscriptionResponse;
use betterlite_openai::chat::deployment::{ChatDeployment, OpenAiDefaults};
use betterlite_openai::speech::request::SpeechOptions;
use futures_util::stream::{self, BoxStream};
use futures_util::{Stream, StreamExt as _};
use rcgen::{Certificate, generate_simple_self_signed};
use rstest::rstest;
use rustls::{
    ServerConfig,
    crypto::aws_lc_rs,
    pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
    server::Acceptor,
};
use secrecy::SecretString;
use tokio::fs::write;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::{LazyConfigAcceptor, TlsAcceptor};
use tower::ServiceExt as _;

use crate::api::audio_routes::calls::{
    AudioCallType, AudioCalls, AudioFailure, AudioHooks, HttpFailure, ServedSpeech,
    ServedTranscription, SpeechCallInput, TranscriptionCallInput,
    generic_failure as generic_exception, text_field,
};
use crate::api::audio_routes::{AudioState, router as audio_router};
use crate::api::request_intake::{IntakeCaller, IntakeFailure};
use crate::api::request_setup::RoutePreparation;
use crate::app::inference::router_completion::tests::install_router;
use crate::auth::auth_identity::AuthContext;
use crate::routes::tests::{router as server_router, state_for, state_in};

pub(super) const SPEECH_BODY: &str = r#"{"model":"tts","input":"hello","voice":"alloy"}"#;

pub(super) const SPEECH_CONFIG: &str = "\
model_list:
  - model_name: tts
    litellm_params:
      model: openai/tts-1
      api_base: http://127.0.0.1:9/v1
      api_key: sk-upstream
";

pub(super) const WHISPER_CONFIG: &str = "\
model_list:
  - model_name: whisper
    litellm_params:
      model: openai/whisper-1
      api_base: http://127.0.0.1:9/v1
      api_key: sk-upstream
";

pub(super) const BOTH_CONFIG: &str = "\
model_list:
  - model_name: tts
    litellm_params:
      model: openai/tts-1
      api_base: http://127.0.0.1:9/v1
      api_key: sk-upstream
  - model_name: whisper
    litellm_params:
      model: openai/whisper-1
      api_base: http://127.0.0.1:9/v1
      api_key: sk-upstream
";

// master_key set: an omitted or wrong bearer must be refused before the route runs
pub(super) const AUTH_CONFIG: &str = "\
general_settings:
  master_key: sk-test
model_list:
  - model_name: tts
    litellm_params:
      model: openai/tts-1
      api_base: http://127.0.0.1:9/v1
      api_key: sk-upstream
  - model_name: whisper
    litellm_params:
      model: openai/whisper-1
      api_base: http://127.0.0.1:9/v1
      api_key: sk-upstream
";

// the moderation defaults are the ones transcription reads; completion and image_generation must be ignored
pub(super) const MODERATION_CONFIG: &str = "\
general_settings:
  moderation_model: moderator
  completion_model: completion
  image_generation_model: image
model_list:
  - model_name: whisper
    litellm_params:
      model: openai/whisper-1
      api_base: http://127.0.0.1:9/v1
      api_key: sk-upstream
";

// one model with a configured upload limit, one without
pub(super) const LIMITED_CONFIG: &str = "\
model_list:
  - model_name: whisper
    litellm_params:
      model: openai/whisper-1
      api_base: http://127.0.0.1:9/v1
      api_key: sk-upstream
      max_file_size_mb: 1
  - model_name: unlimited
    litellm_params:
      model: openai/whisper-1
      api_base: http://127.0.0.1:9/v1
      api_key: sk-upstream
";

pub(super) fn config_with(source: &str, environment: &[(&str, &str)]) -> Config {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    ConfigLoader { lookup }
        .load(source)
        .expect("the audio config loads")
}

pub(super) fn audio_state(
    config: &Config,
    user_model: Option<&str>,
    calls: &Arc<FakeCalls>,
    hooks: Option<&Arc<FakeHooks>>,
) -> AudioState {
    let owned_calls: Arc<FakeCalls> = Arc::clone(calls);
    let erased_hooks: Arc<dyn AudioHooks> = match hooks {
        Some(shared) => Arc::<FakeHooks>::clone(shared),
        None => Arc::new(NoHooks),
    };
    AudioState {
        config: Arc::new(config.clone()),
        user_model: user_model.map(str::to_owned),
        calls: owned_calls,
        preparation: Arc::new(BodyPreparation),
        hooks: erased_hooks,
        upload_closes: Arc::new(AtomicUsize::new(0)),
    }
}

// the deployment the speech route hands the provider, resolved from the config loader's own params
pub(super) fn speech_deployment(api_base: Option<&str>) -> ChatDeployment {
    let listed = ModelDeployment {
        model_name: String::from("tts"),
        litellm_params: LiteLlmParams {
            ssl_verify: None,
            model: Some(String::from("openai/tts-1")),
            api_base: api_base.map(str::to_owned),
            api_key: Some(SecretString::from("sk-upstream")),
            api_version: None,
            timeout: None,
            stream_timeout: None,
            max_retries: None,
            rpm: None,
            tpm: None,
            weight: None,
        },
        model_info: ModelInfo::default(),
    };
    ChatDeployment::resolve(&listed, &OpenAiDefaults::default()).expect("the deployment resolves")
}

#[derive(Clone, Debug)]
pub(super) struct SpeechRecord {
    pub(super) model: String,
    pub(super) input: String,
    pub(super) voice: String,
    pub(super) headers_supplied: bool,
    pub(super) options: SpeechOptions,
}

#[derive(Clone, Debug)]
pub(super) struct TranscriptionRecord {
    pub(super) model: String,
    pub(super) data: JsonObject,
    pub(super) filename: String,
    pub(super) content_type: String,
    pub(super) file: Vec<u8>,
}

#[derive(Clone, Debug)]
struct TranscriptionAnswer {
    response: TranscriptionResponse,
    additional_headers: AdditionalHeaders,
    model_id: String,
    api_base: String,
}

struct SpeechPlan {
    content_type: Option<String>,
    chunks: Vec<Vec<u8>>,
    streamed: Option<BoxStream<'static, Result<Vec<u8>, HttpError>>>,
    failure: Option<AudioFailure>,
}

impl SpeechPlan {
    fn bytes(chunks: Vec<Vec<u8>>, content_type: Option<String>) -> Self {
        Self {
            content_type,
            chunks,
            streamed: None,
            failure: None,
        }
    }
}

pub(super) struct FakeCalls {
    speech_calls: Mutex<Vec<SpeechRecord>>,
    transcription_calls: Mutex<Vec<TranscriptionRecord>>,
    speech_plan: Mutex<SpeechPlan>,
    transcription_plan: Mutex<Result<TranscriptionAnswer, AudioFailure>>,
}

impl FakeCalls {
    pub(super) fn new() -> Arc<Self> {
        Arc::new(Self {
            speech_calls: Mutex::new(Vec::new()),
            transcription_calls: Mutex::new(Vec::new()),
            speech_plan: Mutex::new(SpeechPlan::bytes(vec![vec![0_u8, 1, 2]], None)),
            transcription_plan: Mutex::new(Ok(transcription_answer(r#"{"text":"Hello"}"#))),
        })
    }

    pub(super) fn speech_bytes(&self, source: &[&[u8]], content_type: Option<&str>) {
        let planned = source.iter().map(|chunk| chunk.to_vec()).collect();
        *self.speech_plan.lock().unwrap() =
            SpeechPlan::bytes(planned, content_type.map(str::to_owned));
    }

    pub(super) fn speech_stream(&self, streamed: BoxStream<'static, Result<Vec<u8>, HttpError>>) {
        *self.speech_plan.lock().unwrap() = SpeechPlan {
            content_type: None,
            chunks: Vec::new(),
            streamed: Some(streamed),
            failure: None,
        };
    }

    pub(super) fn speech_failure(&self, failure: AudioFailure) {
        *self.speech_plan.lock().unwrap() = SpeechPlan {
            content_type: None,
            chunks: Vec::new(),
            streamed: None,
            failure: Some(failure),
        };
    }

    pub(super) fn transcription_body(&self, body: &str) {
        *self.transcription_plan.lock().unwrap() = Ok(transcription_answer(body));
    }

    pub(super) fn transcription_headers(&self, headers: AdditionalHeaders) {
        let mut plan = self.transcription_plan.lock().unwrap();
        if let Ok(answer) = plan.as_mut() {
            answer.additional_headers = headers;
        }
    }

    pub(super) fn transcription_failure(&self, failure: AudioFailure) {
        *self.transcription_plan.lock().unwrap() = Err(failure);
    }

    pub(super) fn last_speech(&self) -> SpeechRecord {
        self.speech_calls
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("a speech provider call")
    }

    pub(super) fn speech_count(&self) -> usize {
        self.speech_calls.lock().unwrap().len()
    }

    pub(super) fn last_transcription(&self) -> TranscriptionRecord {
        self.transcription_calls
            .lock()
            .unwrap()
            .last()
            .cloned()
            .expect("a transcription provider call")
    }

    pub(super) fn transcription_count(&self) -> usize {
        self.transcription_calls.lock().unwrap().len()
    }
}

#[async_trait]
impl AudioCalls for FakeCalls {
    async fn speech(&self, call: SpeechCallInput<'_>) -> Result<ServedSpeech, AudioFailure> {
        self.speech_calls.lock().unwrap().push(SpeechRecord {
            model: call.model.to_owned(),
            input: call.input.to_owned(),
            voice: call.named_voice()?.to_owned(),
            headers_supplied: call.headers_supplied,
            options: call.options,
        });
        let mut plan = self.speech_plan.lock().unwrap();
        if let Some(failure) = plan.failure.clone() {
            return Err(failure);
        }
        let configured = plan.streamed.take();
        let body = configured.map_or_else(
            || {
                let items: Vec<Result<Vec<u8>, HttpError>> =
                    plan.chunks.iter().cloned().map(Ok).collect();
                stream::iter(items).boxed()
            },
            |streamed| streamed,
        );
        Ok(ServedSpeech {
            response_cost: None,
            content_type: plan.content_type.clone(),
            body,
            model_id: String::from("model-id-speech"),
            api_base: String::from("http://tts.mock/v1"),
        })
    }

    async fn transcription(
        &self,
        call: TranscriptionCallInput<'_>,
    ) -> Result<ServedTranscription, AudioFailure> {
        self.transcription_calls
            .lock()
            .unwrap()
            .push(TranscriptionRecord {
                model: call.model.to_owned(),
                data: call.data.clone(),
                filename: call.upload.filename.clone(),
                content_type: call.upload.content_type.clone(),
                file: call.upload.file_content.clone(),
            });
        self.transcription_plan
            .lock()
            .unwrap()
            .clone()
            .map(|answer| ServedTranscription {
                response: answer.response,
                additional_headers: answer.additional_headers,
                model_id: answer.model_id,
                api_base: answer.api_base,
                cache_key: None,
            })
    }
}

fn transcription_answer(body: &str) -> TranscriptionAnswer {
    TranscriptionAnswer {
        response: serde_json::from_str(body).expect("the provider answer parses"),
        additional_headers: AdditionalHeaders::new(),
        model_id: String::from("model-id-transcription"),
        api_base: String::from("http://whisper.mock/v1"),
    }
}

#[derive(Clone, Debug)]
pub(super) struct SeenCall {
    pub(super) call_type: AudioCallType,
    pub(super) call_id: String,
    pub(super) data: JsonObject,
}

#[derive(Default)]
pub(super) struct FakeHooks {
    pre_call_failure: Mutex<Option<AudioFailure>>,
    answer: Mutex<Option<HeaderMap>>,
    seen: Mutex<Vec<SeenCall>>,
    failures: Mutex<Vec<AudioFailure>>,
}

impl FakeHooks {
    pub(super) fn new() -> Arc<Self> {
        Arc::default()
    }

    pub(super) fn only_failure(&self) -> AudioFailure {
        let mut failures = self.failures.lock().unwrap();
        assert_eq!(failures.len(), 1);
        failures.pop().unwrap()
    }

    pub(super) fn fail_pre_call(&self, failure: AudioFailure) {
        *self.pre_call_failure.lock().unwrap() = Some(failure);
    }

    pub(super) fn answer_headers(&self, headers: HeaderMap) {
        *self.answer.lock().unwrap() = Some(headers);
    }

    pub(super) fn seen(&self) -> Vec<SeenCall> {
        self.seen.lock().unwrap().clone()
    }

    fn record(&self, call_type: AudioCallType, call_id: String, data: &JsonObject) {
        self.seen.lock().unwrap().push(SeenCall {
            call_type,
            call_id,
            data: data.clone(),
        });
    }
}

#[async_trait]
impl AudioHooks for FakeHooks {
    async fn pre_call_hook(
        &self,
        call_type: AudioCallType,
        _key: &UserAPIKeyAuth,
        data: &mut JsonObject,
    ) -> Result<(), AudioFailure> {
        let call_id = text_field(data, "litellm_call_id").unwrap_or_default();
        self.record(call_type, call_id.to_owned(), data);
        self.pre_call_failure
            .lock()
            .unwrap()
            .clone()
            .map_or_else(|| Ok(()), Err)
    }

    fn request_succeeded(&self, _call_id: &str) {}

    async fn response_headers_hook(
        &self,
        _key: &UserAPIKeyAuth,
        data: &JsonObject,
        _response: &JsonValue,
        _request_headers: &HeaderMap,
    ) -> HeaderMap {
        // the headers hook runs after the pre-call hook, so the call type is the one that hook saw
        let call_type = self
            .seen()
            .first()
            .expect("the pre-call hook ran first")
            .call_type;
        self.record(call_type, String::new(), data);
        self.answer.lock().unwrap().clone().unwrap_or_default()
    }

    async fn post_call_failure_hook(
        &self,
        _key: &UserAPIKeyAuth,
        _data: &JsonObject,
        failure: &AudioFailure,
    ) {
        self.failures.lock().unwrap().push(failure.clone());
    }
}

// the hooks of a route built without ProxyLogging: every step passes the call through
pub(crate) struct NoHooks;

#[async_trait]
impl AudioHooks for NoHooks {
    async fn pre_call_hook(
        &self,
        _call_type: AudioCallType,
        _key: &UserAPIKeyAuth,
        _data: &mut JsonObject,
    ) -> Result<(), AudioFailure> {
        Ok(())
    }

    fn request_succeeded(&self, _call_id: &str) {}

    async fn response_headers_hook(
        &self,
        _key: &UserAPIKeyAuth,
        _data: &JsonObject,
        _response: &JsonValue,
        _request_headers: &HeaderMap,
    ) -> HeaderMap {
        HeaderMap::new()
    }

    async fn post_call_failure_hook(
        &self,
        _key: &UserAPIKeyAuth,
        _data: &JsonObject,
        _failure: &AudioFailure,
    ) {
    }
}

// a preparation with no server behind it: the route data is the body as decoded
pub(crate) struct BodyPreparation;

impl RoutePreparation for BodyPreparation {
    fn prepare(&self, _caller: &IntakeCaller, body: &[u8]) -> Result<RequestData, IntakeFailure> {
        serde_json::from_slice(body).map_err(|error| IntakeFailure {
            status: StatusCode::BAD_REQUEST,
            error_type: "invalid_request_error",
            param: None,
            message: error.to_string(),
        })
    }
}

pub(super) fn header_map(pairs: &[(&str, &str)]) -> HeaderMap {
    let mut headers = HeaderMap::new();
    for (name, value) in pairs {
        headers.insert(
            HeaderName::from_bytes(name.as_bytes()).expect("the header name"),
            HeaderValue::from_str(value).expect("the header value"),
        );
    }
    headers
}

pub(super) fn http_failure(status: u16, detail: &str, pairs: &[(&str, &str)]) -> AudioFailure {
    AudioFailure::Http(Box::new(HttpFailure {
        status,
        detail: detail.to_owned(),
        headers: header_map(pairs),
    }))
}

pub(super) fn generic_failure(message: &str) -> AudioFailure {
    AudioFailure::Other(generic_exception(
        message.to_owned(),
        None,
        None,
        None,
        None,
    ))
}

pub(super) fn proxy_failure(exception: ProxyException) -> AudioFailure {
    AudioFailure::Proxy(Box::new(exception))
}

pub(super) fn user_caller(id: &str) -> AuthContext {
    AuthContext {
        principal: Principal {
            principal_type: PrincipalType::Human,
            subject: id.to_owned(),
            issuer: None,
            audience: Vec::new(),
            user: Some(UserIdentity {
                id: id.to_owned(),
                external_id: None,
                user_name: None,
                email: None,
                display_name: None,
            }),
            organization: None,
            teams: Vec::new(),
            project: None,
            end_user: None,
            roles: Vec::new(),
            scopes: Vec::new(),
            auth_method: AuthMethod::ApiKey,
            credential_ref: CredentialRef::default(),
            network: NetworkContext::default(),
            source_key: SourceKey::default(),
        },
    }
}

// a caller whose source key carries rate limits, so the key headers have values to answer with
pub(super) fn key_caller(fields: &str) -> AuthContext {
    let decoded: BTreeMap<String, JsonData> = serde_json::from_str(fields).expect("the key fields");
    let record = UserAPIKeyAuth::construct(AuthInput::Dict(decoded)).expect("a key record");
    let mut caller = user_caller("key-user");
    caller.principal.source_key = SourceKey(Some(record));
    caller
}

pub(super) async fn post(
    state: AudioState,
    uri: &str,
    headers: &[(&str, &str)],
    caller: Option<AuthContext>,
    body: Body,
) -> Response {
    let mut builder = Request::post(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(body).expect("the request builds");
    if let Some(context) = caller {
        request.extensions_mut().insert(context);
    }
    audio_router(state)
        .oneshot(request)
        .await
        .expect("the audio router answers")
}

pub(super) async fn post_json(state: AudioState, uri: &str, body: &str) -> Response {
    post(
        state,
        uri,
        &[("content-type", "application/json")],
        None,
        Body::from(body.to_owned()),
    )
    .await
}

pub(super) async fn receive<T>(socket: &mut T) -> String
where
    T: AsyncRead + Unpin + Send,
{
    let mut buffer = Vec::new();
    while read_request(&mut buffer.as_slice()).is_err() {
        assert!(buffer.len() < 8192);
        assert_ne!(socket.read_buf(&mut buffer).await.unwrap(), 0);
    }
    String::from_utf8(buffer).unwrap()
}

pub(super) fn speech_tls(protocol: &[u8]) -> TlsAcceptor {
    let (mut server, _certificate) = speech_server();
    server.alpn_protocols.push(protocol.to_vec());
    TlsAcceptor::from(Arc::new(server))
}

fn speech_server() -> (ServerConfig, Certificate) {
    let pair = generate_simple_self_signed(vec![String::from("localhost")]).unwrap();
    let key = PrivatePkcs8KeyDer::from(pair.signing_key.serialize_der());
    let server = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![pair.cert.der().clone()], PrivateKeyDer::Pkcs8(key))
        .unwrap();
    (server, pair.cert)
}

pub(super) async fn trusted_submission(path: &Path) -> TlsAcceptor {
    let (server, certificate) = speech_server();
    write(path, certificate.pem()).await.unwrap();
    TlsAcceptor::from(Arc::new(server))
}

pub(super) async fn reject_untrusted_poll(listener: &TcpListener, trusted: TlsAcceptor) {
    let (initial, _peer) = listener.accept().await.unwrap();
    let mut submit = trusted.accept(initial).await.unwrap();
    let sent = receive(&mut submit).await;
    assert!(sent.starts_with("POST /shared/v1/text_to_speech "));
    assert!(sent.contains("authorization: Bearer deployed\r\n"));
    submit
        .write_all(&reply("200 OK", &[], r#"{"id":"job"}"#))
        .await
        .unwrap();
    let (poll, _address) = listener.accept().await.unwrap();
    // A different certificate on the same origin must fail before the poll sends its bearer.
    speech_tls(b"http/1.1").accept(poll).await.unwrap_err();
}

pub(super) async fn serve_untrusted_artifact(listener: &TcpListener) {
    let (socket, _peer) = timeout(Duration::from_secs(5), listener.accept())
        .await
        .unwrap()
        .unwrap();
    let mut stream = speech_tls(b"http/1.1").accept(socket).await.unwrap();
    let request = receive(&mut stream).await;
    assert!(request.starts_with("GET /audio "));
    assert!(!request.contains("authorization:"));
    stream
        .write_all(&reply("200 OK", &[], "ID3"))
        .await
        .unwrap();
}

pub(super) async fn speech_tunnel(proxy: &TcpListener, host: &str, establish: bool) -> TcpStream {
    let (mut socket, _peer) = proxy.accept().await.unwrap();
    assert!(
        receive(&mut socket)
            .await
            .starts_with(&format!("CONNECT {host}:443 "))
    );
    if establish {
        socket
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .unwrap();
    }
    socket
}

pub(super) enum ConnectFailure {
    BeforeReply,
    Eof,
    Reset,
    Alert,
}

pub(super) async fn fail_tunnel(proxy: &TcpListener, failure: ConnectFailure) {
    let establish = !matches!(failure, ConnectFailure::BeforeReply);
    let initial = speech_tunnel(proxy, "speech.test", establish).await;
    if !establish {
        return;
    }
    // Wait for the ClientHello so the failure happens after the client accepted CONNECT.
    let mut hello = LazyConfigAcceptor::new(Acceptor::default(), initial)
        .await
        .unwrap();
    match failure {
        ConnectFailure::BeforeReply | ConnectFailure::Eof => {}
        ConnectFailure::Reset => hello.io.set_zero_linger().unwrap(),
        // TLS fatal handshake_failure.
        ConnectFailure::Alert => hello
            .io
            .write_all(b"\x15\x03\x03\x00\x02\x02\x28")
            .await
            .unwrap(),
    }
}

pub(super) async fn body_json(response: Response) -> JsonValue {
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body reads");
    serde_json::from_slice(&bytes).expect("the response body is JSON")
}

pub(super) async fn body_bytes(response: Response) -> Vec<u8> {
    to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("the response body reads")
        .to_vec()
}

pub(super) fn header_text(response: &Response, name: &str) -> Option<String> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

pub(super) struct Part<'part> {
    pub(super) name: &'part str,
    pub(super) filename: Option<&'part str>,
    pub(super) content_type: Option<&'part str>,
    pub(super) value: &'part [u8],
}

pub(super) fn multipart(parts: &[Part<'_>]) -> (String, Vec<u8>) {
    let boundary = "b083-boundary";
    let mut body = Vec::new();
    for part in parts {
        body.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
        let mut disposition = format!("Content-Disposition: form-data; name=\"{}\"", part.name);
        if let Some(filename) = part.filename {
            disposition.push_str("; filename=\"");
            disposition.push_str(filename);
            disposition.push('"');
        }
        body.extend_from_slice(disposition.as_bytes());
        body.extend_from_slice(b"\r\n");
        if let Some(content_type) = part.content_type {
            body.extend_from_slice(format!("Content-Type: {content_type}\r\n").as_bytes());
        }
        body.extend_from_slice(b"\r\n");
        body.extend_from_slice(part.value);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (format!("multipart/form-data; boundary={boundary}"), body)
}

pub(super) fn transcription_form(model: &str) -> (String, Vec<u8>) {
    multipart(&[
        Part {
            name: "file",
            filename: Some("a.wav"),
            content_type: Some("audio/wav"),
            value: b"RIFF-wav",
        },
        Part {
            name: "model",
            filename: None,
            content_type: None,
            value: model.as_bytes(),
        },
    ])
}

pub(super) fn full_router(config: &Config) -> Router {
    let server_state = state_for(config);
    assert!(install_router(&server_state, false));
    server_router(server_state, Router::new(), Router::new())
}

// a real request the auth middleware sees before any audio route runs
pub(super) fn authenticated_request(uri: &str, bearer: Option<&str>) -> Request<Body> {
    let transcription = uri.ends_with("transcriptions");
    let (content_type, body) = if transcription {
        transcription_form("whisper")
    } else {
        (
            String::from("application/json"),
            SPEECH_BODY.as_bytes().to_vec(),
        )
    };
    let mut builder = Request::post(uri)
        .header("content-type", content_type)
        .header("x-litellm-call-id", "auth-call");
    if let Some(header) = bearer {
        builder = builder.header("authorization", header);
    }
    builder.body(Body::from(body)).expect("the request builds")
}

// a provider stream that records its own release, so a dropped client body proves the upstream one was dropped
pub(super) struct ReleasingStream {
    items: IntoIter<Vec<u8>>,
    released: Arc<AtomicBool>,
    second_seen: Arc<AtomicBool>,
    polls: usize,
}

impl ReleasingStream {
    fn new(items: Vec<Vec<u8>>, released: Arc<AtomicBool>, second_seen: Arc<AtomicBool>) -> Self {
        Self {
            items: items.into_iter(),
            released,
            second_seen,
            polls: 0,
        }
    }
}

impl Stream for ReleasingStream {
    type Item = Result<Vec<u8>, HttpError>;

    fn poll_next(mut self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.as_mut().get_mut();
        this.polls = this.polls.saturating_add(1);
        if this.polls == 2 {
            this.second_seen.store(true, Ordering::SeqCst);
        }
        Poll::Ready(this.items.next().map(Ok))
    }
}

impl Drop for ReleasingStream {
    fn drop(&mut self) {
        self.released.store(true, Ordering::SeqCst);
    }
}

pub(super) type ReleasingSource = (
    BoxStream<'static, Result<Vec<u8>, HttpError>>,
    Arc<AtomicBool>,
    Arc<AtomicBool>,
);

pub(super) fn releasing_source(items: Vec<Vec<u8>>) -> ReleasingSource {
    let released = Arc::new(AtomicBool::new(false));
    let second_seen = Arc::new(AtomicBool::new(false));
    let stream = ReleasingStream::new(items, Arc::clone(&released), Arc::clone(&second_seen));
    let boxed: BoxStream<'static, Result<Vec<u8>, HttpError>> = Box::pin(stream);
    (boxed, released, second_seen)
}

pub(super) fn json_list(items: &[&str]) -> Json {
    Json::List(
        items
            .iter()
            .map(|item| Json::Text((*item).to_owned()))
            .collect(),
    )
}

fn eden_audio_router(alias: &str, model: &str, base: &str) -> Router {
    let source = format!(
        "general_settings: {{master_key: sk-test}}\nrouter_settings: {{num_retries: 0}}\nmodel_list:\n  - model_name: {alias}\n    litellm_params: {{model: edenai/{model}}}\n",
    );
    let pairs = [
        ("EDENAI_API_BASE", base),
        ("EDENAI_API_KEY", "sk-eden-test"),
    ];
    let environment = pairs.map(|(key, value)| (key.to_owned(), value.to_owned()));
    let state = state_in(&config_with(&source, &pairs), BTreeMap::from(environment));
    assert!(install_router(&state, false));
    server_router(state, Router::new(), Router::new())
}

const RATE_LIMITED: &str = r#"{"error":{"message":"Rate limit exceeded"}}"#;
const MISTRAL_ERROR: &str = r#"{"error":{"message":"Mistral API raised a streaming error"}}"#;

#[derive(Clone, Copy)]
enum EdenAudio {
    Speech,
    Transcription,
    TranscriptionWithoutCost,
    InvalidTranscription,
    Embedded(u16),
}

#[rstest]
#[case::speech(EdenAudio::Speech)]
#[case::transcription(EdenAudio::Transcription)]
#[case::untrusted_string_cost(EdenAudio::TranscriptionWithoutCost)]
#[case::invalid_transcription(EdenAudio::InvalidTranscription)]
#[case::embedded_rate_limit(EdenAudio::Embedded(429))]
#[case::embedded_mistral_error(EdenAudio::Embedded(500))]
#[tokio::test]
async fn eden_audio_gateway(#[case] kind: EdenAudio) {
    let speech = matches!(kind, EdenAudio::Speech);
    let (alias, model, endpoint) = if speech {
        ("tts", "openai/tts-1", "speech")
    } else {
        ("whisper", "openai/whisper-1", "transcriptions")
    };
    let (media, body) = match kind {
        EdenAudio::Speech => ("audio/mpeg", "eden-speech"),
        EdenAudio::Transcription => ("application/json", r#"{"text":"lake","cost":0.125}"#),
        EdenAudio::TranscriptionWithoutCost => ("application/json", r#"{"text":"lake"}"#),
        EdenAudio::InvalidTranscription => ("application/json", "{"),
        EdenAudio::Embedded(429) => ("application/json", RATE_LIMITED),
        EdenAudio::Embedded(_) => ("application/json", MISTRAL_ERROR),
    };
    let mut headers = vec![("content-type", media), ("x-edenai-cost", "0.125")];
    if matches!(kind, EdenAudio::TranscriptionWithoutCost) {
        headers.push(("x-litellm-response-cost", "99"));
    }
    let upstream = serve(reply("200 OK", &headers, body), Duration::ZERO).unwrap();
    let app = eden_audio_router(alias, model, &format!("http://{}/v3", upstream.address));
    let request = authenticated_request(&format!("/v1/audio/{endpoint}"), Some("Bearer sk-test"));
    let response = app.oneshot(request).await.unwrap();
    let mut tasks = JoinSet::new();
    tasks.spawn_blocking(move || upstream.finish());
    let sent = tasks.join_next().await.unwrap().unwrap().unwrap();
    let line = format!("POST /v3/audio/{endpoint} ");
    assert!(sent.line.starts_with(&line));
    let head = sent.head.to_ascii_lowercase();
    assert!(head.contains("authorization: bearer sk-eden-test\r\n"));
    assert!(sent.body.contains(model));
    assert_eden_audio(response, kind).await;
}

async fn assert_eden_audio(response: Response, kind: EdenAudio) {
    if matches!(kind, EdenAudio::InvalidTranscription) {
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    } else if let EdenAudio::Embedded(status) = kind {
        let expected = JsonValue::from((status == 429).then_some("throttling_error"));
        assert_eq!(response.status().as_u16(), status);
        let error = body_json(response).await;
        assert_eq!(error.pointer("/error/type"), Some(&expected));
    } else {
        assert_eden_success(response, kind).await;
    }
}

async fn assert_eden_success(response: Response, kind: EdenAudio) {
    assert_eq!(response.status(), StatusCode::OK);
    let cost = header_text(&response, "x-litellm-response-cost");
    let expected = (!matches!(kind, EdenAudio::TranscriptionWithoutCost)).then_some("0.125");
    assert_eq!(cost.as_deref(), expected);
    if matches!(kind, EdenAudio::Speech) {
        assert_eq!(response.headers()["content-type"], "audio/mpeg");
        assert_eq!(body_bytes(response).await, b"eden-speech");
    } else {
        assert_eq!(body_json(response).await["text"], "lake");
    }
}
