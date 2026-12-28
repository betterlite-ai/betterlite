#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Future, poll_fn};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::speech_call::Settings;
use betterlite_config::types::ProxyTrust;
use betterlite_context::media_config_selection::text_to_speech::TextToSpeechConfigTag;
use betterlite_error::envelope::WireField;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{serve, serve_each};
use betterlite_openai::api::speech_provider_contract::SpeechVoice;
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::live::fake::live_with_reader;
use futures_util::future::join;
use http::HeaderMap;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::time::{sleep, timeout};
use url::Url;

use super::live_reads::http::{cyberark_secrets, vault_secrets};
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

pub(super) async fn submission_timeout(tag: TextToSpeechConfigTag, partial: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let configs = SpeechProviderConfigs::default();
    let mut call = mapped_call(&configs, tag, None, "{}");
    call.timeout_seconds = 0.25_f64;
    call.api_base = Some(format!("http://{}", listener.local_addr().unwrap()));
    let provider = call.provider.clone();
    let operations = ProviderSpeechOperations {
        transport: &client(),
        settings: &globals(),
        secrets: &live_with_reader(Arc::default(), None, Arc::default()),
        credentials: None,
    };
    let slow = async {
        let (mut socket, _address) = listener.accept().await.unwrap();
        let mut buffer = [0_u8; 2048];
        assert_ne!(socket.read(&mut buffer).await.unwrap(), 0);
        if partial {
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n{")
                .await
                .unwrap();
        }
        sleep(Duration::from_millis(500)).await;
    };
    let (result, ()) = timeout(Duration::from_secs(5), join(operations.execute(call), slow))
        .await
        .unwrap();
    assert_submission_error(&result.unwrap_err(), &provider, 408, &WireField::Null);
}

async fn managed_key(tag: TextToSpeechConfigTag, secrets: &LiveSecrets) {
    let capture = SpeechRequestCapture {
        request: Mutex::default(),
    };
    let operations = ProviderSpeechOperations {
        transport: &capture,
        settings: &Settings::default(),
        secrets,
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
}

pub(super) async fn vault_key(tag: TextToSpeechConfigTag, key: &str) {
    let response = reply("200 OK", &[], r#"{"data":{"data":{"key":"managed"}}}"#);
    let server = serve(response, Duration::ZERO).unwrap();
    managed_key(tag, &vault_secrets(server.address, key)).await;
    assert_eq!(
        server.finish().unwrap().line,
        format!("GET /v1/secret/data/{key} HTTP/1.1")
    );
}

pub(super) async fn cyberark_key(tag: TextToSpeechConfigTag, key: &str) {
    let server = serve_each(vec![
        reply("200 OK", &[], "token"),
        reply("200 OK", &[], "managed"),
    ])
    .unwrap();
    managed_key(tag, &cyberark_secrets(server.address, key)).await;
    let calls = server.finish().unwrap();
    assert_eq!(
        calls.last().unwrap().line,
        format!("GET /secrets/default/variable/{key} HTTP/1.1")
    );
}
