#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, poll_fn, ready};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::speech_call::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;
use betterlite_error::envelope::WireField;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse, base_builder};
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use betterlite_test_ports::refused_port::RefusedPort;
use futures_util::future::join;
use http::HeaderMap;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};
use url::Url;

use super::live_reads::http::Store;
use super::{
    ProviderSpeechOperations, SpeechProviderConfigs, SpeechRequestCapture, eleven_operation,
    object, options,
};
use crate::api::runway::tasks::poll::TaskTransport;
use crate::api::runway::video_lifecycle::artifact::ArtifactTransport;
use crate::api::speech_call::error::{SpeechCallError, SpeechFailure, exception};
use crate::api::speech_call::operations::{
    SpeechConfigSource as _, SpeechOperation, SpeechOperationKind, SpeechOperations as _,
};
use crate::api::speech_providers::operations::SpeechClients;

pub(super) fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

pub(super) fn globals() -> Settings {
    let loader = ConfigLoader {
        lookup: BTreeMap::<String, String>::new(),
    };
    loader
        .load("litellm_settings: {api_key: global, api_base: 'https://global.test'}")
        .unwrap()
        .sections
        .speech_call
}

pub(super) fn mapped_call<'config>(
    configs: &'config SpeechProviderConfigs,
    tag: TextToSpeechConfigTag,
    voice: Option<SpeechVoice>,
    params: &str,
) -> SpeechOperation<'config> {
    let (provider, model, kind) = match tag {
        TextToSpeechConfigTag::Minimax => ("minimax", "speech-02-hd", SpeechOperationKind::Generic),
        TextToSpeechConfigTag::RunwayML => (
            "runwayml",
            "eleven_multilingual_v2",
            SpeechOperationKind::Dispatch,
        ),
        TextToSpeechConfigTag::ElevenLabs
        | TextToSpeechConfigTag::AWSPolly
        | TextToSpeechConfigTag::AzureAVA
        | TextToSpeechConfigTag::VertexAILyria
        | TextToSpeechConfigTag::VertexAI
        | TextToSpeechConfigTag::Mistral
        | TextToSpeechConfigTag::EdenAI => panic!("unexpected provider"),
    };
    let config = configs.config(tag).unwrap();
    let (mapped, optional_params) =
        config.map_openai_params(model, object(params), &options(voice, "{}"));
    SpeechOperation {
        kind,
        provider: provider.to_owned(),
        model: model.to_owned(),
        config_tag: Some(tag),
        voice: mapped,
        optional_params,
        litellm_params: object("{}"),
        timeout_seconds: 10.0,
        ..eleven_operation(config)
    }
}

impl TaskTransport for SpeechRequestCapture {
    fn get(
        &self,
        _url: Url,
        _headers: HeaderMap,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        poll_fn(|_| panic!("this call must not poll"))
    }
}

impl ArtifactTransport for SpeechRequestCapture {
    fn fetch(
        &self,
        _request: OutboundRequest,
        _max_bytes: usize,
    ) -> impl Future<Output = Result<UpstreamResponse, TransportError>> + Send {
        poll_fn(|_| panic!("this call must not download audio"))
    }
}

pub(super) fn assert_submission_error(
    error: &SpeechCallError,
    provider: &str,
    status: u16,
    error_type: &WireField,
) {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH).unwrap();
    let mapped = exception(error, "speech", provider, &redactor);
    let SpeechFailure::Mapped(class) = mapped.failure else {
        panic!("submission errors must carry their provider status")
    };
    let metadata = class.metadata();
    assert_eq!(metadata.status_code, status);
    assert_eq!(metadata.code, status.to_string());
    assert_eq!(&metadata.error_type, error_type);
    assert_eq!(metadata.param, WireField::Null);
}

pub(super) fn provider_at(address: SocketAddr) -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    let builder = base_builder().resolve("speech.test", address);
    let limits = TransportLimits {
        connect_timeout: Duration::from_millis(250),
        read_timeout: Duration::from_millis(250),
        ..TransportLimits::DEFAULT
    };
    ProxiedClient::build(builder, &Arc::new(policy), limits).unwrap()
}

pub(super) async fn submission_timeout(tag: TextToSpeechConfigTag, partial: bool, attempts: usize) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, tag, None, "{}");
    call.timeout_seconds = 0.25_f64;
    // An explicit URL port would override the first client's DNS answer.
    call.api_base = Some(String::from("http://speech.test"));
    let provider = call.provider.clone();
    let address = listener.local_addr().unwrap();
    let refused = (attempts == 2).then(|| RefusedPort::bind().unwrap());
    let transport = SpeechClients {
        shared: &provider_at(refused.as_ref().map_or(address, |port| port.address)),
        tasks: &client(),
        shared_poll: None,
        // Single attempts also exercise timeouts while consuming a streaming speech reply.
        deployment: refused.as_ref().map(|_| "voice"),
        httpx: false,
        runway_versions: &[],
        fresh: || ready(Some(provider_at(address))),
    };
    let operations = ProviderSpeechOperations {
        transport: &transport,
        settings: &globals(),
        secrets: &live_with_reader(Arc::default(), None, Arc::default()),
        credentials: None,
    };
    let exchange = join(operations.execute(call), stall_post(listener, partial));
    let (result, ()) = timeout(Duration::from_secs(5), exchange).await.unwrap();
    if attempts == 2 {
        assert_submission_error(
            &result.unwrap_err(),
            &provider,
            500,
            &WireField::Text(String::from("internal_server_error")),
        );
    } else {
        assert_submission_error(&result.unwrap_err(), &provider, 408, &WireField::Null);
    }
}

async fn stall_post(listener: TcpListener, partial: bool) {
    let (mut socket, _address) = listener.accept().await.unwrap();
    let mut buffer = [0_u8; 2048];
    let size = socket.read(&mut buffer).await.unwrap();
    assert!(buffer.get(..size).unwrap().starts_with(b"POST "));
    if partial {
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{")
            .await
            .unwrap();
    }
    sleep(Duration::from_millis(500)).await;
}

pub(super) async fn managed_key(tag: TextToSpeechConfigTag, store: Store, key: &str) {
    let (secrets, lookup) = store.start(key);
    let capture = SpeechRequestCapture {
        request: Mutex::default(),
    };
    let operations = ProviderSpeechOperations {
        transport: &capture,
        settings: &Settings::default(),
        secrets: &secrets,
        credentials: None,
    };
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, tag, None, "{}");
    call.api_base = Some(String::from("https://voice.test"));
    // The capture deliberately returns an empty response after authentication.
    let error = operations.execute(call).await.unwrap_err();
    assert!(matches!(error, SpeechCallError::Provider { .. }));
    let sent = capture.request.lock().unwrap().take().unwrap();
    assert_eq!(sent.headers["authorization"], "Bearer managed");
    lookup.assert_read();
}
