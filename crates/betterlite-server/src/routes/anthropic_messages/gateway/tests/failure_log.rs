#![cfg(test)]

use std::collections::BTreeMap;
use std::io::Write as _;
use std::ptr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::to_bytes;
use axum::http::{Method, Response, StatusCode};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::api::messages_dispatch::records::MessagesDispatchInput;
use betterlite_core::api::messages_native_call::records::MessagesNativeCallResult;
use betterlite_core::api::messages_native_execute::entry::MessagesEntryResult;
use betterlite_core::api::messages_native_execute::error::MessagesExecuteError;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::{ProxiedClient, base_builder};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_logging::logging_state::LoggingState;
use betterlite_router_ports::call_ports::MessagesDispatcher;
use betterlite_sdk::call_wrapper::state::LoggingHandle;
use betterlite_sdk::router_generic::ports::MessagesLog;
use bytes::Bytes;
use flate2::Compression;
use flate2::write::{GzEncoder, ZlibEncoder};
use futures_util::StreamExt as _;
use futures_util::future::{Either, join, select};
use futures_util::stream;
use h2::Reason;
use h2::server::handshake;
use http::response::Builder;
use rcgen::generate_simple_self_signed;
use rstest::rstest;
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use secrecy::SecretString;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_util::task::TaskTracker;
use tower::ServiceExt as _;

use super::super::GatewayRouterMessages;
use super::super::bridge::clients::stream_client;
use super::super::bridge::logging::message_exception;
use super::super::port::stream::host_stream;
use super::bridge_log::{self, fixture, streamed, summary_fixture};
use super::pending::register_pending;
use super::{
    COMPLETION, GatewayMessagesDispatch, MESSAGE, answer_of, answering, anthropic_config,
    anthropic_request, anthropic_yaml, chat_config, clock, error_of, no_interceptors, object,
    text_of,
};
use crate::api::anthropic_messages_routes::handler::MESSAGES_PATH;
use crate::api::anthropic_messages_routes::tests::support::{
    CALL_ID, DispatchReply, harness, hidden, logging_state, message_body, request,
};
use crate::app::inference::router_completion::proxy_seam;
use crate::app::inference::router_completion::tests::state_from;
use crate::app::pass_through::routes::deps::runtime::shared_runtime;
use crate::messages_call::outcome::{MessagesDispatch as _, MessagesOutcome};
use crate::messages_call::{Context, MessagesCallError};
use crate::proxy_logging::failure_ports::tests::record_failures;
use crate::routes::chat::call_hooks::tests::drain_tasks;
use crate::routes::tests::{state_for, state_in};
use crate::sse_data_generator::types::FailureType;
use crate::state::ServerState;

const ANTHROPIC_ERROR: &str =
    r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad input"}}"#;
const OPENAI_ERROR: &str =
    r#"{"error":{"message":"bad input","type":"invalid_request_error","param":null,"code":null}}"#;

// the two frames a cut stream delivers before its connection drops short of the declared length
const CUT_STREAM: &str = concat!(
    "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[],\"model\":\"claude-3-haiku-20240307\",\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":7,\"output_tokens\":0}}}\n\n",
    "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n"
);
const CUT_HEADERS: &str = "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: 8192\r\nconnection: close\r\n\r\n";

// the second chunk after the fixture's first one carries the usage, then the upstream sends a frame no parser reads
const BRIDGED_CUT: &str = concat!(
    "data: {\"id\":\"chatcmpl-1\",\"object\":\"chat.completion.chunk\",\"created\":1730000000,\"model\":\"gpt-4o-mini\",\"choices\":[],\"usage\":{\"prompt_tokens\":31,\"completion_tokens\":4,\"total_tokens\":35}}\n\n",
    "data: invalid\n\n"
);

fn rejecting(status: &str, body: &str) -> Serving {
    serve(
        reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .unwrap()
}

#[rstest]
#[case::with_state(true)]
#[case::without_state(false)]
#[tokio::test]
async fn gateway_failure_log_a_failed_native_call_logs_once_on_the_requests_state(
    #[case] supplied: bool,
) {
    let upstream = rejecting("500 Internal Server Error", ANTHROPIC_ERROR);
    let base = format!("http://{}", upstream.address);
    let server = state_for(&anthropic_config(&base));
    let seen = record_failures(&server);
    let dispatch = GatewayMessagesDispatch::new(&server, no_interceptors(), clock());
    let state = supplied.then(|| Arc::new(Mutex::new(logging_state())));
    let failure = error_of(dispatch.dispatch(anthropic_request(&base, ""), state).await);
    assert_eq!(failure.status(), 500);
    upstream.finish().unwrap();
    drain_tasks(&server).await;
    let expected = if supplied {
        vec![Some(CALL_ID.to_owned())]
    } else {
        Vec::new()
    };
    assert_eq!(seen.call_ids(), expected);
}

#[tokio::test]
async fn gateway_failure_log_an_unbounded_queue_is_rejected_before_streaming() {
    let base = "http://127.0.0.1:1";
    let mut config = anthropic_config(base);
    config.sections.messages_native_stream.queue_maxsize = 0;
    let server = state_for(&config);
    let seen = record_failures(&server);
    let dispatch = GatewayMessagesDispatch::new(&server, no_interceptors(), clock());
    let state = Arc::new(Mutex::new(logging_state()));
    let data = anthropic_request(base, r#","stream":true"#);
    let failure = error_of(dispatch.dispatch(data, Some(state)).await);
    assert!(
        failure
            .to_string()
            .contains("ANTHROPIC_MESSAGES_STREAM_RELAY_QUEUE_MAXSIZE")
    );
    drain_tasks(&server).await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
}

fn bind_request(
    gateway: &GatewayRouterMessages,
    state: &Arc<Mutex<LoggingState>>,
) -> Arc<dyn MessagesDispatcher> {
    gateway
        .bind_logging(MessagesLog {
            logging: LoggingHandle {
                state: Arc::clone(state),
                correlation: Arc::default(),
                deferred: Arc::default(),
            },
            superseded: Arc::default(),
        })
        .unwrap()
}

fn routed_request(base: &str) -> MessagesDispatchInput {
    let mut input: MessagesDispatchInput = serde_json::from_str(&format!(
        r#"{{"request":{{"model":"anthropic/claude-3-haiku-20240307","messages":[{{"role":"user","content":"hi"}}],"max_tokens":16,"api_base":"{base}"}}}}"#
    )).unwrap();
    input.request.as_mut().unwrap().api_key = Some(SecretString::from("sk-provider"));
    input
}

#[tokio::test]
async fn gateway_failure_log_a_routed_native_failure_uses_the_bound_log() {
    let upstream = rejecting("500 Internal Server Error", ANTHROPIC_ERROR);
    let base = format!("http://{}", upstream.address);
    let server = state_for(&anthropic_config(&base));
    let seen = record_failures(&server);
    let seam = proxy_seam(&server).unwrap();
    let gateway = GatewayRouterMessages::new(&server, &seam).unwrap();
    let state = Arc::new(Mutex::new(logging_state()));
    let bound = bind_request(&gateway, &state);
    let failure = bound.dispatch(routed_request(&base)).await.err().unwrap();
    assert_eq!(failure.status, Some(500));
    upstream.finish().unwrap();
    drain_tasks(&server).await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    let held = state.lock().unwrap();
    let details: JsonValue = serde_json::to_value(&held.model_call_details).unwrap();
    let information = &details["standard_logging_object"]["error_information"];
    assert_eq!(information["error_class"], failure.class.as_str());
}

#[rstest]
#[case::bound_failure(true, Some(500))]
#[case::unbound_failure(false, Some(500))]
#[case::bound_success(true, None)]
#[tokio::test]
async fn gateway_failure_log_routed_chat_uses_only_its_bound_state(
    #[case] bound: bool,
    #[case] failure_status: Option<u16>,
) {
    let upstream = if failure_status.is_some() {
        rejecting("500 Internal Server Error", OPENAI_ERROR)
    } else {
        answering(COMPLETION)
    };
    let run = fixture(&chat_config(&format!("http://{}/v1", upstream.address)));
    let seam = proxy_seam(&run.server).unwrap();
    let gateway = GatewayRouterMessages::new(&run.server, &seam).unwrap();
    let dispatcher: Arc<dyn MessagesDispatcher> = if bound {
        bind_request(&gateway, &run.state)
    } else {
        Arc::new(gateway)
    };
    let input = serde_json::from_str(
        r#"{"request":{"model":"openai/gpt-4o-mini","max_tokens":16,"messages":[{"role":"user","content":"hi"}]}}"#,
    ).unwrap();
    let MessagesNativeCallResult::Chat(call) = dispatcher.dispatch(input).await.unwrap().result
    else {
        panic!("expected a chat bridge call");
    };
    let reply = dispatcher.chat(*call).await;
    if let Some(status) = failure_status {
        assert_eq!(reply.err().unwrap().status, Some(status));
    } else {
        let answer = reply.unwrap();
        assert_eq!(answer.source.model().as_deref(), Some("openai/gpt-4o-mini"));
    }
    let sent = upstream.finish().unwrap();
    assert!(sent.line.contains("/chat/completions"));
    drain_tasks(&run.server).await;
    if bound && failure_status.is_some() {
        assert_eq!(run.failures.call_ids(), vec![Some(CALL_ID.to_owned())]);
    } else {
        assert!(run.failures.call_ids().is_empty());
    }
}

fn stream_server(base: &str, settings: &str, variable: Option<(&str, &str)>) -> Arc<ServerState> {
    let environment = variable
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.to_owned()))
        .collect::<BTreeMap<_, _>>();
    let loader = ConfigLoader {
        lookup: environment,
    };
    let mut yaml = anthropic_yaml(base);
    yaml.push_str(settings);
    let config = loader.load(&yaml).unwrap();
    state_in(&config, loader.lookup)
}

#[rstest]
#[case::default_aiohttp("", None, "ReadError")]
#[case::empty_flag("", Some(("LITELLM_HTTP2", "")), "ReadError")]
#[case::http2_disabled("", Some(("LITELLM_HTTP2", "false")), "ReadError")]
#[case::http2_enabled("", Some(("LITELLM_HTTP2", "true")), "RemoteProtocolError")]
#[case::http2_config("litellm_settings: {http2: true}", Some(("LITELLM_HTTP2", "false")), "RemoteProtocolError")]
#[case::aiohttp_disabled(
    "litellm_settings: {disable_aiohttp_transport: true}",
    None,
    "RemoteProtocolError"
)]
#[case::environment_override("environment_variables: {LITELLM_HTTP2: 'false'}", Some(("LITELLM_HTTP2", "true")), "ReadError")]
#[case::httpx_transport("", Some(("DISABLE_AIOHTTP_TRANSPORT", "true")), "RemoteProtocolError")]
#[case::aiohttp_restored(
    "environment_variables: {DISABLE_AIOHTTP_TRANSPORT: 'false'}",
    Some(("DISABLE_AIOHTTP_TRANSPORT", "true")),
    "ReadError"
)]
#[tokio::test]
async fn gateway_failure_log_a_native_stream_cut_mid_way_logs_its_partial_usage(
    #[case] settings: &str,
    #[case] variable: Option<(&str, &str)>,
    #[case] class: &str,
) {
    let upstream = broken_stream();
    let base = format!("http://{}", upstream.address);
    let server = stream_server(&base, settings, variable);
    assert_stream_failure(&server, &base, class, &Notify::new()).await;
    upstream.finish().unwrap();
}

#[rstest]
#[case::aiohttp("wrong", None, "ReadError")]
#[case::httpx("wrong", Some(("LITELLM_HTTP2", "true")), "RemoteProtocolError")]
#[case::overflow("10000000000000000", Some(("LITELLM_HTTP2", "true")), "RemoteProtocolError")]
#[case::trailer("0\r\nbad name: value\r\n", Some(("LITELLM_HTTP2", "true")), "RemoteProtocolError")]
#[tokio::test]
async fn gateway_failure_log_bad_chunk_framing_uses_the_selected_transport(
    #[case] malformed: &str,
    #[case] variable: Option<(&str, &str)>,
    #[case] class: &str,
) {
    let length = CUT_STREAM.len();
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n{length:x}\r\n{CUT_STREAM}\r\n{malformed}\r\n"
    );
    let upstream = serve(response.into_bytes(), Duration::ZERO).unwrap();
    let base = format!("http://{}", upstream.address);
    let server = stream_server(&base, "", variable);
    assert_stream_failure(&server, &base, class, &Notify::new()).await;
    upstream.finish().unwrap();
}

#[derive(Debug)]
enum Http2End {
    StreamReset,
    ConnectionEof,
    TcpReset,
    ShortBody,
    LongBody,
    PartialData,
    ExtraFrame,
    UnfinishedTrailers,
    EarlyTrailers,
    UndeclaredTrailers,
    ShortGzip,
    ShortDeflate,
    GzipTrailers,
    GzipCrc,
    DeflateChecksum,
    GzipReset,
}

const HTTPX: Option<(&str, &str)> = Some(("LITELLM_HTTP2", "true"));

#[rstest]
#[case::aiohttp(Some(Http2End::StreamReset), None, "ReadError")]
#[case::httpx_stream_reset(Some(Http2End::StreamReset), HTTPX, "RemoteProtocolError")]
#[case::httpx_socket_reset(None, HTTPX, "ReadError")]
#[case::http2_eof_after_data(Some(Http2End::ConnectionEof), HTTPX, "RemoteProtocolError")]
#[case::http2_tcp_reset(Some(Http2End::TcpReset), HTTPX, "ReadError")]
#[case::short_final_data(Some(Http2End::ShortBody), HTTPX, "InvalidBodyLengthError")]
#[case::long_final_data(Some(Http2End::LongBody), HTTPX, "InvalidBodyLengthError")]
#[case::partial_data_frame(Some(Http2End::PartialData), HTTPX, "RemoteProtocolError")]
#[case::trailers_without_end_stream(Some(Http2End::UnfinishedTrailers), HTTPX, "ProtocolError")]
#[case::trailers_before_declared_length(
    Some(Http2End::EarlyTrailers),
    HTTPX,
    "InvalidBodyLengthError"
)]
#[case::trailers_without_length(Some(Http2End::UndeclaredTrailers), HTTPX, "ProtocolError")]
#[case::extra_frame_after_complete_body(Some(Http2End::ExtraFrame), HTTPX, "ProtocolError")]
#[case::gzip_short_final_data(Some(Http2End::ShortGzip), HTTPX, "InvalidBodyLengthError")]
#[case::deflate_short_final_data(Some(Http2End::ShortDeflate), HTTPX, "InvalidBodyLengthError")]
#[case::complete_gzip_bad_trailers(Some(Http2End::GzipTrailers), HTTPX, "ProtocolError")]
#[case::gzip_bad_crc(Some(Http2End::GzipCrc), HTTPX, "DecodingError")]
#[case::deflate_bad_checksum(Some(Http2End::DeflateChecksum), HTTPX, "DecodingError")]
#[case::gzip_transport_reset(Some(Http2End::GzipReset), HTTPX, "RemoteProtocolError")]
#[case::aiohttp_gzip_bad_crc(Some(Http2End::GzipCrc), None, "ReadError")]
#[case::aiohttp_partial_data(Some(Http2End::PartialData), None, "ReadError")]
#[case::aiohttp_eof(Some(Http2End::ConnectionEof), None, "ReadError")]
#[case::aiohttp_short_body(Some(Http2End::ShortBody), None, "ReadError")]
#[tokio::test]
async fn gateway_failure_log_distinguishes_http2_and_tcp_resets_after_headers(
    #[case] http2: Option<Http2End>,
    #[case] variable: Option<(&str, &str)>,
    #[case] class: &str,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls = http2.is_some() && variable == HTTPX;
    let (scheme, settings) = if tls {
        (
            "https",
            "litellm_settings: {ssl_verify: false, http2: true}",
        )
    } else {
        ("http", "")
    };
    let base = format!("{scheme}://{}", listener.local_addr().unwrap());
    let mut server = stream_server(&base, settings, variable);
    if http2.is_some() && !tls {
        // Force h2c on the fixture connection independently of LiteLLM's transport selection.
        let state = Arc::get_mut(&mut server).unwrap();
        let client = base_builder()
            .no_proxy()
            .http2_prior_knowledge()
            .build()
            .unwrap();
        Arc::get_mut(&mut state.executor).unwrap().client.client = client;
    }
    let first = Notify::new();
    let request = assert_stream_failure(&server, &base, class, &first);
    let upstream = async {
        let (socket, _peer) = listener.accept().await.unwrap();
        serve_cut(socket, &first, http2, tls).await;
    };
    timeout(Duration::from_secs(10), join(request, upstream))
        .await
        .unwrap();
}

async fn serve_cut(mut socket: TcpStream, first: &Notify, http2: Option<Http2End>, tls: bool) {
    let Some(ending) = http2 else {
        socket.readable().await.unwrap();
        let response = format!("{CUT_HEADERS}{CUT_STREAM}");
        socket.write_all(response.as_bytes()).await.unwrap();
        first.notified().await;
        socket.set_zero_linger().unwrap();
        return;
    };
    if matches!(ending, Http2End::TcpReset) {
        socket.set_zero_linger().unwrap();
    }
    if tls {
        let pair = generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
        let provider = Arc::new(aws_lc_rs::default_provider());
        let keys = PrivatePkcs8KeyDer::from(pair.signing_key.serialize_der());
        let mut config = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![pair.cert.der().clone()], PrivateKeyDer::Pkcs8(keys))
            .unwrap();
        config.alpn_protocols.push(b"h2".to_vec());
        let session = TlsAcceptor::from(Arc::new(config))
            .accept(socket)
            .await
            .unwrap();
        end_after_chunk(session, first, &ending).await;
    } else {
        end_after_chunk(socket, first, &ending).await;
    }
}

fn encoded_data(ending: &Http2End) -> (Builder, Bytes) {
    let mut head = Response::builder().header("content-type", "text/event-stream");
    let input = CUT_STREAM.as_bytes();
    let data = if matches!(
        ending,
        Http2End::ShortGzip | Http2End::GzipTrailers | Http2End::GzipCrc | Http2End::GzipReset
    ) {
        head = head.header("content-encoding", "gzip");
        let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
        gzip.write_all(input).unwrap();
        Bytes::from(gzip.finish().unwrap())
    } else if matches!(ending, Http2End::ShortDeflate | Http2End::DeflateChecksum) {
        head = head.header("content-encoding", "deflate");
        let mut deflate = ZlibEncoder::new(Vec::new(), Compression::fast());
        deflate.write_all(input).unwrap();
        Bytes::from(deflate.finish().unwrap())
    } else {
        Bytes::from_static(input)
    };
    (head, data)
}

fn first_data(ending: &Http2End) -> (Response<()>, Bytes, Bytes) {
    let (head, mut data) = encoded_data(ending);
    if matches!(ending, Http2End::GzipCrc | Http2End::DeflateChecksum) {
        let length = data.len();
        let size = if matches!(ending, Http2End::GzipCrc) {
            8
        } else {
            4
        };
        let mut footer = data.split_off(length.checked_sub(size).unwrap()).to_vec();
        *footer.first_mut().unwrap() ^= 1;
        let response = head.header("content-length", length).body(()).unwrap();
        return (response, data, Bytes::from(footer));
    }
    let tail = final_data(ending, &mut data);
    if matches!(ending, Http2End::UndeclaredTrailers) {
        return (head.body(()).unwrap(), data, tail);
    }
    let length = if matches!(
        ending,
        Http2End::UnfinishedTrailers | Http2End::GzipTrailers | Http2End::ExtraFrame
    ) {
        data.len()
    } else {
        data.len().saturating_add(2)
    };
    (
        head.header("content-length", length).body(()).unwrap(),
        data,
        tail,
    )
}

fn final_data(ending: &Http2End, data: &mut Bytes) -> Bytes {
    match ending {
        Http2End::ShortGzip | Http2End::ShortDeflate | Http2End::GzipReset => {
            data.split_off(data.len().saturating_sub(1))
        }
        Http2End::ShortBody | Http2End::ExtraFrame => Bytes::from_static(b"x"),
        Http2End::LongBody => Bytes::from_static(b"xyz"),
        Http2End::UnfinishedTrailers
        | Http2End::EarlyTrailers
        | Http2End::GzipCrc
        | Http2End::DeflateChecksum
        | Http2End::UndeclaredTrailers
        | Http2End::GzipTrailers
        | Http2End::PartialData
        | Http2End::StreamReset
        | Http2End::ConnectionEof
        | Http2End::TcpReset => Bytes::new(),
    }
}

async fn end_after_chunk<S>(mut socket: S, first: &Notify, ending: &Http2End)
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut connection = handshake(&mut socket).await.unwrap();
    let (request, mut respond) = connection.accept().await.unwrap().unwrap();
    assert_eq!(request.method(), Method::POST);
    let (head, data, tail) = first_data(ending);
    let mut body = respond.send_response(head, false).unwrap();
    body.send_data(data, false).unwrap();
    // Fail only after the client reads DATA so the response has already started.
    assert!(matches!(
        select(Box::pin(first.notified()), Box::pin(connection.accept())).await,
        Either::Left(_)
    ));
    match ending {
        Http2End::StreamReset | Http2End::GzipReset => body.send_reset(Reason::PROTOCOL_ERROR),
        Http2End::TcpReset => return,
        Http2End::ShortBody
        | Http2End::LongBody
        | Http2End::ExtraFrame
        | Http2End::GzipCrc
        | Http2End::DeflateChecksum
        | Http2End::ShortGzip
        | Http2End::ShortDeflate => {
            body.send_data(tail, true).unwrap();
        }
        Http2End::ConnectionEof
        | Http2End::PartialData
        | Http2End::UnfinishedTrailers
        | Http2End::EarlyTrailers
        | Http2End::UndeclaredTrailers
        | Http2End::GzipTrailers => {
            drop(connection);
            assert_eq!(body.stream_id().as_u32(), 1);
            close_frame(socket, ending).await;
            return;
        }
    }
    connection.graceful_shutdown();
    assert!(connection.accept().await.is_none());
}

async fn close_frame<S>(mut socket: S, ending: &Http2End)
where
    S: AsyncWrite + Unpin,
{
    // h2 won't generate incomplete DATA or trailer HEADERS with only END_HEADERS set.
    if matches!(ending, Http2End::PartialData) {
        socket
            .write_all(&[0, 0, 2, 0, 1, 0, 0, 0, 1, b'x'])
            .await
            .unwrap();
    }
    if !matches!(ending, Http2End::PartialData | Http2End::ConnectionEof) {
        socket
            .write_all(&[0, 0, 1, 1, 4, 0, 0, 0, 1, 0x90])
            .await
            .unwrap();
    }
    socket.shutdown().await.unwrap();
}

#[tokio::test]
async fn gateway_failure_log_httpx_gzip_crc_failure_over_http1() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = stream_server(
        &base,
        "litellm_settings: {disable_aiohttp_transport: true}",
        None,
    );
    let first = Notify::new();
    let request = assert_stream_failure(&server, &base, "DecodingError", &first);
    let upstream = async {
        let (mut socket, _peer) = listener.accept().await.unwrap();
        let mut input = [0_u8; 2048];
        assert!(socket.read(&mut input).await.unwrap() > 0);
        let (_head, data, footer) = first_data(&Http2End::GzipCrc);
        let length = data.len().checked_add(footer.len()).unwrap();
        let headers = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-encoding: gzip\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n"
        );
        socket.write_all(headers.as_bytes()).await.unwrap();
        socket.write_all(&data).await.unwrap();
        first.notified().await;
        socket.write_all(&footer).await.unwrap();
        socket.shutdown().await.unwrap();
    };
    timeout(Duration::from_secs(10), join(request, upstream))
        .await
        .unwrap();
}

#[tokio::test]
async fn gateway_failure_log_nonstreaming_uses_the_decoding_client() {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::fast());
    gzip.write_all(MESSAGE.as_bytes()).unwrap();
    let data = gzip.finish().unwrap();
    let length = data.len();
    let mut response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-encoding: gzip\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n"
    ).into_bytes();
    response.extend(data);
    let upstream = serve(response, Duration::ZERO).unwrap();
    let base = format!("http://{}", upstream.address);
    let server = stream_server(&base, "litellm_settings: {http2: true}", None);
    let seen = record_failures(&server);
    let dispatch = GatewayMessagesDispatch::new(&server, no_interceptors(), clock());
    let state = Arc::new(Mutex::new(logging_state()));
    let answer = dispatch
        .dispatch(anthropic_request(&base, ""), Some(state))
        .await
        .unwrap();
    upstream.finish().unwrap();
    drain_tasks(&server).await;
    assert_eq!(text_of(&answer_of(answer)), Some("hello"));
    assert!(seen.call_ids().is_empty());
}

#[test]
fn gateway_failure_log_startup_preserves_duplicate_deployment_clients() {
    let yaml = "model_list:
  - model_name: first
    model_info: {id: /v1/messages}
    litellm_params: {model: openai/gpt-4o, ssl_verify: true}
  - model_name: second
    model_info: {id: /v1/messages}
    litellm_params: {model: openai/gpt-4o, ssl_verify: false}";
    let variables = BTreeMap::from([("LITELLM_HTTP2".to_owned(), "true".to_owned())]);
    let server = state_from(yaml, &variables);
    let base = &server.executor.client;
    let variants = &base.deployments[MESSAGES_PATH].deployments;
    let encoded = stream_client(base);
    assert!(!ptr::eq(base, encoded));
    assert!(Arc::ptr_eq(&base.policy, &encoded.policy));
    assert!(TaskTracker::ptr_eq(&base.tracker, &encoded.tracker));
    assert_eq!(encoded.limits.read_timeout, base.limits.read_timeout);
    assert!(!Arc::ptr_eq(
        &variants["0"].deployments,
        &variants["1"].deployments
    ));
    let mut mocked = base.clone();
    mocked.network_mock = true;
    assert!(ptr::eq(stream_client(&mocked), &mocked));
}

#[test]
fn gateway_failure_log_network_mock_keeps_the_mock_transport() {
    let server = state_from(
        "litellm_settings: {http2: true, network_mock: true}",
        &BTreeMap::new(),
    );
    let base = &server.executor.client;
    assert!(base.network_mock);
    assert!(ptr::eq(stream_client(base), base));
}

#[tokio::test]
async fn gateway_failure_log_router_prefers_the_supplied_call_client() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://provider.invalid:{}", address.port());
    let server = stream_server(&base, "litellm_settings: {http2: true}", None);
    let transport = &server.executor.client;
    let builder = base_builder()
        .resolve("provider.invalid", address)
        .http2_prior_knowledge()
        .no_gzip();
    let supplied = ProxiedClient::build(builder, &transport.policy, transport.limits).unwrap();
    let mut input = routed_request(&base);
    let call = input.request.as_mut().unwrap();
    call.client = Some(supplied);
    call.stream = true;
    let first = Notify::new();
    let request = routed_stream_failure(&server, input, &first);
    let upstream = async {
        let (socket, _peer) = listener.accept().await.unwrap();
        end_after_chunk(socket, &first, &Http2End::ShortGzip).await;
    };
    timeout(Duration::from_secs(10), join(request, upstream))
        .await
        .unwrap();
}

async fn routed_stream_failure(
    server: &Arc<ServerState>,
    input: MessagesDispatchInput,
    first: &Notify,
) {
    let runtime = shared_runtime(server).unwrap();
    let seen = record_failures(server);
    let seam = proxy_seam(server).unwrap();
    let gateway = GatewayRouterMessages::new(server, &seam).unwrap();
    let state = Arc::new(Mutex::new(logging_state()));
    let bound = bind_request(&gateway, &state);
    let MessagesNativeCallResult::Native(native) = bound.dispatch(input).await.unwrap().result
    else {
        panic!("expected native dispatch");
    };
    let MessagesEntryResult::Stream(mut body) = *native else {
        panic!("expected a stream");
    };
    assert!(body.next_chunk().await.unwrap().is_some());
    first.notify_one();
    while let Ok(next) = body.next_chunk().await {
        assert!(next.is_some(), "the routed reader missed the failure");
    }
    drop(body);
    runtime.worker.flush().await;
    drain_tasks(server).await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    assert!(seen.total_tokens()[0] >= 7_i64);
    let held = state.lock().unwrap();
    let details: JsonValue = serde_json::to_value(&held.model_call_details).unwrap();
    let information = &details["standard_logging_object"]["error_information"];
    assert_eq!(information["error_class"], "InvalidBodyLengthError");
}

#[rstest]
#[case::custom_connection(false)]
#[case::supplied_transport(true)]
#[tokio::test]
async fn gateway_failure_log_http2_uses_the_supplied_stream_transport(
    #[case] replace_transport: bool,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let base = format!("http://provider.invalid:{}", address.port());
    let settings = if replace_transport {
        "litellm_settings: {http2: true}"
    } else {
        ""
    };
    let mut server = stream_server(&base, settings, HTTPX);
    let state = Arc::get_mut(&mut server).unwrap();
    let transport = &mut Arc::get_mut(&mut state.executor).unwrap().client;
    let builder = base_builder()
        .no_proxy()
        .resolve("provider.invalid", address)
        .http2_prior_knowledge()
        .no_gzip();
    if replace_transport {
        assert!(!ptr::eq(stream_client(transport), transport));
        *transport = ProxiedClient::build(builder, &transport.policy, transport.limits).unwrap();
    } else {
        transport.client = builder.build().unwrap();
    }
    assert!(ptr::eq(stream_client(transport), transport));
    let first = Notify::new();
    let request = assert_stream_failure(&server, &base, "InvalidBodyLengthError", &first);
    let upstream = async {
        let (socket, _peer) = listener.accept().await.unwrap();
        end_after_chunk(socket, &first, &Http2End::ShortGzip).await;
    };
    timeout(Duration::from_secs(10), join(request, upstream))
        .await
        .unwrap();
}

async fn assert_stream_failure(server: &Arc<ServerState>, base: &str, class: &str, first: &Notify) {
    let runtime = shared_runtime(server).unwrap();
    let seen = record_failures(server);
    let dispatch = GatewayMessagesDispatch::new(server, no_interceptors(), clock());
    let state = Arc::new(Mutex::new(logging_state()));
    let data = anthropic_request(base, r#","stream":true"#);
    let answer = dispatch
        .dispatch(data, Some(Arc::clone(&state)))
        .await
        .unwrap();
    let MessagesOutcome::Stream { mut source, .. } = answer else {
        panic!("expected a stream");
    };
    assert!(matches!(source.items.next().await, Some(Ok(_))));
    first.notify_one();
    let reads = source.items.collect::<Vec<_>>().await;
    let Some(Err(error)) = reads.last() else {
        panic!("the attached client missed the upstream error");
    };
    assert_eq!(error.status_code, Some(500));
    assert_eq!(
        error.error_type,
        FailureType::Text("InternalServerError".to_owned())
    );
    runtime.worker.flush().await;
    assert_eq!(runtime.worker.stats().accepted, 1);
    drain_tasks(server).await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    // the message_start frame the client already saw carries seven input tokens
    assert!(seen.total_tokens().iter().all(|total| *total >= 7_i64));
    let held = state.lock().unwrap();
    let details: JsonValue = serde_json::to_value(&held.model_call_details).unwrap();
    let information = &details["standard_logging_object"]["error_information"];
    assert_eq!(information["error_class"], class);
    assert_eq!(information["error_code"], "");
}

#[tokio::test]
async fn gateway_failure_log_a_stream_without_state_keeps_the_read_error() {
    let reads = stream::iter([Err(HttpError::Timeout)]).boxed();
    let mut body = host_stream(reads, None, None);
    let MessagesExecuteError::Raised(error) = body.next_chunk().await.unwrap_err() else {
        panic!("expected the native stream's read exception");
    };
    assert_eq!(error.class, "InternalServerError");
    assert_eq!(error.message, HttpError::Timeout.to_string());
    assert_eq!(error.status, Some(500));
    assert_eq!((error.kind, error.param, error.code), (None, None, None));
}

#[test]
fn gateway_failure_log_a_context_error_keeps_its_class_and_status() {
    let error = MessagesCallError::Context(Context {
        status: 503,
        message: "context editor unavailable".to_owned(),
    });
    let exception = message_exception(&error);
    assert_eq!(exception.class_name, "AnthropicContextManagementError");
    assert_eq!(exception.status_code, Some(503));
    assert_eq!(
        exception.message.as_deref(),
        Some("context editor unavailable")
    );
}

#[rstest]
#[case::upstream("", true)]
#[case::before_the_upstream(r#","model_info":"invalid""#, false)]
#[case::context_trigger_too_low(
    r#","context_management":{"edits":[{"type":"compact_20260112","trigger":{"type":"input_tokens","value":10}}]}"#,
    false
)]
#[tokio::test]
async fn gateway_failure_log_a_failed_bridged_call_logs_once_on_the_requests_state(
    #[case] extra: &str,
    #[case] reaches_upstream: bool,
) {
    let upstream = rejecting("500 Internal Server Error", OPENAI_ERROR);
    let base = format!("http://{}/v1", upstream.address);
    let run = fixture(&chat_config(&base));
    let failure = error_of(
        run.dispatch
            .dispatch(
                bridge_log::routed_request(&run.server, extra),
                Some(Arc::clone(&run.state)),
            )
            .await,
    );
    assert_eq!(failure.status(), if reaches_upstream { 500 } else { 400 });
    // a call refused before the upstream leaves the fixture waiting, so only a sent request is read back
    if reaches_upstream {
        assert!(upstream.finish().unwrap().body.contains("gpt-4o-mini"));
    }
    assert!(run.logged().await.is_empty());
    assert_eq!(run.failures.call_ids(), vec![Some(CALL_ID.to_owned())]);
}

#[tokio::test]
async fn gateway_failure_log_a_bridged_stream_cut_after_two_chunks_logs_their_usage() {
    let (run, frames) = streamed(BRIDGED_CUT, false).await;
    assert!(frames.contains("event: error"), "{frames}");
    assert!(run.logged().await.is_empty());
    assert_eq!(run.failures.call_ids(), vec![Some(CALL_ID.to_owned())]);
    assert_eq!(run.failures.total_tokens(), vec![35_i64]);
}

#[tokio::test]
async fn gateway_failure_log_a_failed_summary_logs_its_own_row_and_the_request_answers() {
    let main = answering(COMPLETION);
    let summary = rejecting("400 Bad Request", OPENAI_ERROR);
    let base = format!("http://{}/v1", main.address);
    let summary_base = format!("http://{}/v1", summary.address);
    let run = summary_fixture(&base, &summary_base, Some(&summary_base), None);
    let history = "hello world ".repeat(30_000);
    let main_id = &run.server.executor.deployments[0].model_id;
    let data = object(&format!(
        r#"{{"model":"openai/gpt-4o-mini","max_tokens":16,"messages":[{{"role":"user","content":"{history}"}}],"model_info":{{"id":"{main_id}"}},"context_management":{{"edits":[{{"type":"compact_20260112","trigger":{{"type":"input_tokens","value":50000}}}}]}}}}"#
    ));
    let body = answer_of(run.send(data).await);
    assert_eq!(text_of(&body), Some("bridged"));
    main.finish().unwrap();
    summary.finish().unwrap();
    let rows = run.logged().await;
    assert_eq!(rows.len(), 1);
    let failed = run.failures.call_ids();
    assert_eq!(failed.len(), 1);
    assert_ne!(failed[0].as_deref(), Some(CALL_ID));
    assert!(failed[0].is_some());
}

fn broken_stream() -> Serving {
    let cut = format!("{CUT_HEADERS}{CUT_STREAM}");
    serve(cut.into_bytes(), Duration::ZERO).unwrap()
}

#[tokio::test]
async fn gateway_failure_log_immediate_failure_during_response_headers() {
    let upstream = broken_stream();
    let base = format!("http://{}", upstream.address);
    let mut route = harness(DispatchReply::Message {
        body: message_body("unused"),
        hidden: hidden(),
    });
    let logger = register_pending(&route.server, false);
    route
        .hooks
        .wait_for_headers
        .set(Arc::clone(&logger.entered))
        .unwrap();
    let runtime = shared_runtime(&route.server).unwrap();
    let dispatch = GatewayMessagesDispatch::new(&route.server, no_interceptors(), clock());
    let services = Arc::get_mut(&mut route.services).unwrap();
    Arc::get_mut(&mut services.pipeline).unwrap().calls.dispatch = Arc::new(dispatch);
    let data = anthropic_request(&base, r#","stream":true"#);
    let incoming = request(Method::POST, MESSAGES_PATH, Some(&data), true);
    // The header hook returns only once the logger is awaiting release on this same reactor.
    let response = timeout(Duration::from_secs(5), route.router().oneshot(incoming))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(response);
    logger.release.notify_one();
    runtime.worker.flush().await;
    assert_eq!(runtime.worker.stats().timed_out, 0);
    upstream.finish().unwrap();
    drain_tasks(&route.server).await;
    runtime.stop_workers().await;
    assert_eq!(route.hooks.failure_states(), vec![Some(CALL_ID.to_owned())]);
}

#[rstest]
#[case::gone(true)]
#[case::attached(false)]
#[tokio::test]
async fn gateway_failure_log_only_a_lost_error_runs_the_detached_route_hook(#[case] gone: bool) {
    let upstream = broken_stream();
    let base = format!("http://{}", upstream.address);
    let mut fixture = harness(DispatchReply::Message {
        body: message_body("unused"),
        hidden: hidden(),
    });
    let server = &fixture.server;
    let seen = record_failures(server);
    let runtime = shared_runtime(server).unwrap();
    let dispatch = GatewayMessagesDispatch::new(server, no_interceptors(), clock());
    let services = Arc::get_mut(&mut fixture.services).unwrap();
    Arc::get_mut(&mut services.pipeline).unwrap().calls.dispatch = Arc::new(dispatch);
    let data = anthropic_request(&base, r#","stream":true"#);
    let incoming = request(Method::POST, MESSAGES_PATH, Some(&data), true);
    let response = fixture.router().oneshot(incoming).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    if gone {
        drop(response);
    } else {
        let wire = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&wire).contains("error"));
    }
    upstream.finish().unwrap();
    drain_tasks(server).await;
    runtime.worker.flush().await;
    assert_eq!(seen.call_ids(), vec![Some(CALL_ID.to_owned())]);
    assert!(seen.total_tokens()[0] >= 7_i64);
    assert_eq!(runtime.messages_worker.stats().accepted, 0);
    // The test generator has no B8632 callback, so these are exclusively detached calls.
    if gone {
        assert_eq!(
            fixture.hooks.failure_states(),
            vec![Some(CALL_ID.to_owned())]
        );
        assert_eq!(fixture.hooks.failures()[0]["model"], data["model"]);
    } else {
        assert!(fixture.hooks.failure_states().is_empty());
    }
}
