#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::io::ErrorKind;
use std::iter::once;
use std::net::TcpListener as ProxyListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::video_router_calls::types::{VideoCallArgs, VideoReply};
use betterlite_error::error::details::ResponseDetails;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve;
use betterlite_logging::payload::response::object_field;
use betterlite_sdk::router_call_contract::executors::GenericExecutors;
use betterlite_sdk::router_generic::ANTHROPIC_MESSAGES;
use pyo3::types::{PyDict, PyDictMethods as _};
use pyo3::{Python, wrap_pymodule};
use pyo3_async_runtimes::tokio::get_runtime;
use rstest::rstest;
use std::fs;
use std::time::Duration;
use tempfile::{Builder, NamedTempFile};

use super::{generic_executors, payload_bytes, video_entries};
use crate::_native as native_module;
use crate::completion::setup::outbound_client;
use crate::messages::session::MessagesCore;
use crate::responses::tool_calls::NativeToolCalls;
use crate::router_call::assembly::{Assembled, AssemblyInput, assemble};
use crate::router_call::convert::{NativeErrorPayload, generic_request};
use crate::router_call::settings::parse_with_environment;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_video_identifiers::ids::encode_video_id_with_provider;
use betterlite_router_ports::router_caches::RouterCaches;
use betterlite_router_ports::router_caches::scheduler::request_scheduler;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::Executor;
use betterlite_sdk::router_container::stack::SessionClock;
use betterlite_sdk::router_video::executor::{VideoEntry, video_executors};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair, KeyUsagePurpose};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio::runtime::Handle;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::{
    ServerConfig,
    crypto::aws_lc_rs,
    pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer},
};

#[rstest]
fn video_names_follow_messages_once_each() {
    let client = outbound_client(&BTreeMap::new()).unwrap();
    let entries = generic_executors(&client, &[], &BTreeMap::new()).unwrap();
    let names = once(ANTHROPIC_MESSAGES)
        .chain(entries.additional.iter().map(|(name, _)| name.as_str()))
        .collect::<Vec<_>>();
    assert_eq!(
        names,
        [
            "anthropic_messages",
            "avideo_generation",
            "avideo_list",
            "avideo_status",
            "avideo_content",
            "avideo_remix",
            "avideo_create_character",
            "avideo_get_character",
            "avideo_edit",
            "avideo_extension",
        ]
    );
}

struct Refused;

#[async_trait]
impl VideoEntry for Refused {
    async fn call(&self, args: VideoCallArgs) -> Result<VideoReply, ErrorClass> {
        assert_eq!(args.fields["video_id"], "vid_1");
        let details = ResponseDetails::for_provider("bad video".to_owned(), None, "openai");
        Err(ErrorClass::BadRequest(Box::new(details)))
    }
}

#[rstest]
#[tokio::test]
async fn video_sdk_failure_keeps_class_and_message() {
    let client = outbound_client(&BTreeMap::new()).unwrap();
    let messages = MessagesCore::build("{}", SecretLookup::environment_only()).unwrap();
    let mut entries = video_entries(&client, &messages, &[], &messages.host.environment).unwrap();
    entries.status = Arc::new(Refused);
    let registered = GenericExecutors::new(video_executors(entries)).unwrap();
    let request =
        generic_request(r#"{"call_type":"avideo_status","args":{"video_id":"vid_1"}}"#).unwrap();
    let executor = registered.executor(&request.call_type).unwrap();
    let Err(error) = executor.call(request).await else {
        panic!("the SDK refused this video")
    };
    let native = NativeErrorPayload::from_generic_error(&error);
    assert_eq!(native.kind, "BadRequestError");
    assert_eq!(native.status_code, Some(400));
    assert_eq!(native.message, "bad video");
    assert_eq!(native.llm_provider.as_deref(), Some("openai"));
}

fn ca_environment(setting: &str, file: &NamedTempFile) -> BTreeMap<String, String> {
    let ca = include_bytes!("../../../../betterlite-http/fuzz/corpus/http_policy/trusted-ca.pem");
    fs::write(file.path(), ca).unwrap();
    BTreeMap::from([
        (setting.to_owned(), file.path().to_str().unwrap().to_owned()),
        ("LITELLM_USER_AGENT".to_owned(), "router-video".to_owned()),
    ])
}

#[rstest]
#[case::page("200 OK", r#"{"data":[]}"#)]
#[case::null_hidden("200 OK", r#"{"data":[],"_hidden_params":null}"#)]
#[case::null_headers(
    "400 Bad Request",
    r#"{"data":[],"_hidden_params":{"additional_headers":null}}"#
)]
#[case::null_model(
    "200 OK",
    r#"{"data":[],"_hidden_params":{"model_id":null,"additional_headers":{"x-provider":"yes"}}}"#
)]
#[case::error_page("400 Bad Request", r#"{"error":{"message":"denied"}}"#)]
#[case::success_envelope("200 OK", r#"{"error":{"message":"denied"}}"#)]
#[tokio::test]
async fn video_list_preserves_routed_pages(#[case] status: &str, #[case] body: &str) {
    let response = video_get("avideo_list", status, body).await.unwrap();
    let VideoReply::Json(value) = response else {
        panic!("expected a video list page")
    };
    assert_eq!(value.get("data").is_some(), body.contains("data"));
    if body.contains("error") {
        assert_eq!(value["error"]["message"], "denied");
    }
    let hidden = &value["_hidden_params"];
    assert_eq!(hidden["model_id"], "east");
    if body.contains("x-provider") {
        assert_eq!(hidden["additional_headers"]["x-provider"], "yes");
    }
    assert_eq!(
        hidden["additional_headers"]["x-litellm-model-group"],
        "public"
    );
}

#[tokio::test]
async fn video_status_decodes_the_body_on_http_errors() {
    let response = video_get(
        "avideo_status",
        "400 Bad Request",
        r#"{"id":"vid-1","object":"video","status":"queued"}"#,
    )
    .await
    .unwrap();
    let VideoReply::Json(value) = response else {
        panic!("expected a video status object")
    };
    assert_eq!(value["status"], "queued");
    let class = video_get(
        "avideo_status",
        "400 Bad Request",
        r#"{"error":{"message":"denied"}}"#,
    )
    .await
    .unwrap_err();
    assert!(matches!(class, ErrorClass::InternalServer(_)));
}

async fn video_get(name: &str, status: &str, body: &str) -> Result<VideoReply, ErrorClass> {
    let client = outbound_client(&BTreeMap::new()).unwrap();
    let messages = MessagesCore::build("{}", SecretLookup::environment_only()).unwrap();
    let entries = video_entries(&client, &messages, &[], &messages.host.environment).unwrap();
    let entry = if name == "avideo_status" {
        entries.status
    } else {
        entries.list
    };
    let server = serve(reply(status, &[], body), Duration::ZERO).unwrap();
    let args = VideoCallArgs {
        fields: serde_json::from_str(&format!(
            r#"{{"custom_llm_provider":"openai","video_id":"vid-1","api_key":"dep","api_base":"http://{}/v1","model_info":{{"id":"east"}},"litellm_metadata":{{"model_group":"public"}}}}"#,
            server.address
        )).unwrap(),
        uploads: Vec::new(),
        specific_deployment: false,
    };
    let result = entry.call(args).await;
    let captured = server.finish().unwrap();
    assert!(captured.line.starts_with("GET /v1/videos"));
    result
}

#[rstest]
#[case::content("SSL_VERIFY", "video")]
#[case::character(
    "SSL_CERT_FILE",
    r#"{"object":"character","id":"char_1","name":"hero","created_at":1}"#
)]
#[tokio::test]
async fn video_credentials_load_private_ca_at_setup(#[case] setting: &str, #[case] response: &str) {
    let file = NamedTempFile::new().unwrap();
    let mut messages = MessagesCore::build("{}", SecretLookup::environment_only()).unwrap();
    messages.host.environment = ca_environment(setting, &file);
    let client = outbound_client(&messages.host.environment).unwrap();
    let entries = video_entries(&client, &messages, &[], &messages.host.environment).unwrap();
    fs::write(file.path(), b"invalid certificate").unwrap();
    let invalid = video_entries(&client, &messages, &[], &messages.host.environment).unwrap();
    let (entry, broken) = if setting == "SSL_VERIFY" {
        (entries.content, invalid.content)
    } else {
        (entries.get_character, invalid.get_character)
    };
    let server = serve(reply("200 OK", &[], response), Duration::ZERO).unwrap();
    let args = VideoCallArgs {
        fields: serde_json::from_str(&format!(
            r#"{{"custom_llm_provider":"openai","video_id":"v","character_id":"char_1","api_base":"http://{}/v1"}}"#,
            server.address
        )).unwrap(),
        uploads: Vec::new(),
        specific_deployment: false,
    };
    let answer = entry.call(args.clone()).await.unwrap();
    match answer {
        VideoReply::Bytes(bytes) => assert_eq!(bytes, response.as_bytes()),
        VideoReply::Json(value) => assert_eq!(value["id"], "char_1"),
    }
    let request = server.finish().unwrap();
    assert!(request.head.contains("user-agent: router-video"));
    let error = broken.call(args).await.unwrap_err();
    assert!(class_message(&error).contains("SSL_CERT_FILE"));
}

fn assembled_video(name: &str, base: &str) -> Executor {
    configured_video(base, None, "", BTreeMap::new())
        .endpoints
        .entries
        .into_iter()
        .find(|(operation, _)| operation == name)
        .unwrap()
        .1
}

fn configured_video(
    base: &str,
    ca: Option<&str>,
    options: &str,
    environment: BTreeMap<String, String>,
) -> Assembled {
    let verify = serde_json::to_string(&ca).unwrap();
    let settings = format!(
        r#"{{"num_retries":0,"model_list":[{{"model_name":"public","litellm_params":{{"model":"openai/sora-2","api_key":"test","api_base":"{base}","ssl_verify":{verify}}}}}]{options}}}"#
    );
    configured_router(&settings, environment)
}

fn configured_router(settings: &str, environment: BTreeMap<String, String>) -> Assembled {
    let config = parse_with_environment(settings, environment).unwrap();
    let input = AssemblyInput {
        pricing: Arc::default(),
        caches: RouterCaches::new(&config.config, None, Arc::new(|| 0.0_f64)).unwrap(),
        scheduler: request_scheduler(&config.config, None, Arc::new(|| 0.0_f64)).unwrap(),
        client: outbound_client(&config.environment).unwrap(),
        config,
        clock: Arc::new(SessionClock::start()),
        runtime: Handle::current(),
        tool_calls: Arc::new(NativeToolCalls::new().unwrap()),
    };
    assemble(input).unwrap()
}

#[tokio::test]
async fn api_key_router_bad_proxy() {
    let environment = BTreeMap::from([("HTTP_PROXY".to_owned(), "http://proxy:bad".to_owned())]);
    let router = configured_video("https://api.openai.com/v1", None, "", environment);
    let request = generic_request(
        r#"{"call_type":"avideo_list","args":{"model":"public","custom_llm_provider":"openai","mock_response":[]}}"#,
    )
    .unwrap();
    let answer = router.generic.generic_call(request).await.unwrap();
    assert!(matches!(answer, GenericOutcome::Json(Json::List(items)) if items.is_empty()));
}

fn identity_environment(
    token: &NamedTempFile,
    mut environment: BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    environment.extend([
        ("DEFAULT_MAX_RETRIES".to_owned(), "0".to_owned()),
        (
            "OPENAI_IDENTITY_PROVIDER_ID".to_owned(),
            "provider".to_owned(),
        ),
        ("OPENAI_SERVICE_ACCOUNT_ID".to_owned(), "account".to_owned()),
        (
            "OPENAI_IDENTITY_TOKEN_FILE".to_owned(),
            token.path().to_str().unwrap().to_owned(),
        ),
    ]);
    environment
}

fn exchange_failure(subject: &str, proxies: BTreeMap<String, String>) -> NativeErrorPayload {
    let token = NamedTempFile::new().unwrap();
    fs::write(token.path(), subject).unwrap();
    let environment = identity_environment(&token, proxies);
    get_runtime().block_on(async {
        let router = configured_router(r#"{"num_retries":0}"#, environment);
        let entries = GenericExecutors::new(router.endpoints.entries).unwrap();
        let request =
            generic_request(r#"{"call_type":"moderation","args":{"input":"hi"}}"#).unwrap();
        let executor = entries.executor(&request.call_type).unwrap();
        let result = timeout(Duration::from_secs(5), executor.call(request))
            .await
            .unwrap();
        let Err(error) = result else {
            panic!("moderation accepted an invalid exchange proxy")
        };
        NativeErrorPayload::from_sdk_error(&error)
    })
}

fn assert_proxy_failure(error: &NativeErrorPayload) {
    assert_eq!(error.kind, "APIConnectionError");
    assert_eq!(error.message, "https://api.openai.com/v1/moderations");
    assert!(error.response_headers.is_none());
}

#[test]
fn exchange_rejects_bad_proxy() {
    let listener = ProxyListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let proxy = format!("http://{}", listener.local_addr().unwrap());
    let bad_http = BTreeMap::from([
        ("HTTP_PROXY".to_owned(), "http://proxy:bad".to_owned()),
        ("HTTPS_PROXY".to_owned(), proxy),
    ]);
    let error = exchange_failure("mounted", bad_http);
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    assert_proxy_failure(&error);
    check_python_proxy_errors();
}

const PYTHON_PROXY_ERRORS: &CStr = c"import asyncio
import os
import sys
from pathlib import Path
from unittest import TestCase
from unittest.mock import patch

with (
    patch.object(sys, 'path', [source, packages, *sys.path]),
    patch.dict(sys.modules, {'betterlite._native': native}),
    patch.dict(os.environ, {'LITELLM_MODE': 'PRODUCTION'}, clear=True),
):
    from betterlite import Router
    from betterlite.exceptions._openai_base import APIConnectionError, SubjectTokenProviderError

    # The unrelated budget client reads proxy settings during package import.
    os.environ.update(settings)
    router = Router(num_retries=0)
    check = TestCase()
    with check.assertRaises(SubjectTokenProviderError) as raised:
        asyncio.run(asyncio.wait_for(router.amoderation(input='hi'), timeout=5))
    check.assertIsNone(raised.exception.response)

    Path(settings['OPENAI_IDENTITY_TOKEN_FILE']).write_text('mounted', encoding='utf-8')
    with check.assertRaises(APIConnectionError) as rejected:
        asyncio.run(asyncio.wait_for(router.amoderation(input='hi'), timeout=5))
    check.assertEqual(rejected.exception.request.url, 'https://api.openai.com/v1/moderations')
";

fn check_python_proxy_errors() {
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("python");
    let packages = python_packages();
    let token = NamedTempFile::new().unwrap();
    let proxy = BTreeMap::from([("HTTPS_PROXY".to_owned(), "http://proxy:bad".to_owned())]);
    let settings = identity_environment(&token, proxy);
    Python::initialize();
    Python::attach(|py| {
        let globals = PyDict::new(py);
        globals
            .set_item("source", source.to_str().unwrap())
            .unwrap();
        globals
            .set_item("packages", packages.to_str().unwrap())
            .unwrap();
        globals.set_item("settings", settings).unwrap();
        let native = wrap_pymodule!(native_module)(py);
        globals.set_item("native", native).unwrap();
        py.run(PYTHON_PROXY_ERRORS, Some(&globals), None).unwrap();
    });
}

fn python_packages() -> PathBuf {
    let project = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/oracle/litellm");
    let version = fs::read_to_string(project.join(".python-version")).unwrap();
    let packages = project.join(format!(".venv/lib/python{}/site-packages", version.trim()));
    // The guardrail tests use the same lock when nextest starts with no oracle environment.
    let lock = fs::File::open(project.join("uv.lock")).unwrap();
    lock.lock().unwrap();
    if !packages.join("pydantic_core").is_dir() {
        #[cfg(target_os = "linux")]
        let mut sync = {
            let mut owned = Command::new("setpriv");
            owned.args(["--pdeathsig", "KILL", "--", "uv"]);
            owned
        };
        #[cfg(not(target_os = "linux"))]
        let mut sync = Command::new("uv");
        let status = sync
            .current_dir(project)
            .args(["sync", "--locked", "--inexact"])
            .status()
            .unwrap();
        assert!(status.success(), "oracle dependency sync failed: {status}");
    }
    packages
}

#[rstest]
#[case::https("HTTPS_PROXY")]
#[case::all("ALL_PROXY")]
fn exchange_rejects_selected_proxy(#[case] mount: &str) {
    let environment = BTreeMap::from([(mount.to_owned(), "http://proxy:bad".to_owned())]);
    let error = exchange_failure("mounted", environment);
    assert_proxy_failure(&error);
}

fn assert_empty_token(error: &NativeErrorPayload) {
    assert_eq!(
        object_field(error.body.as_ref().unwrap(), "type"),
        Some(&Json::Text("SubjectTokenProviderError".to_owned()))
    );
    assert!(error.message.contains("token file"), "{}", error.message);
    assert!(error.message.contains("is empty"), "{}", error.message);
    assert!(error.status_code.is_none());
    assert!(error.response_headers.is_none());
}

#[test]
fn empty_token_before_bad_proxy() {
    let bad_https = BTreeMap::from([("HTTPS_PROXY".to_owned(), "http://proxy:bad".to_owned())]);
    let error = exchange_failure("", bad_https);
    assert_empty_token(&error);
}

#[rstest]
#[case::readable("ftp", "mounted")]
#[case::empty("ftp", "")]
#[case::socks("socks5", "mounted")]
#[case::empty_socks("socks5", "")]
fn unsupported_exchange_proxy(#[case] scheme: &str, #[case] subject: &str) {
    let listener = ProxyListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let proxy = format!("{scheme}://{}", listener.local_addr().unwrap());
    let environment = BTreeMap::from([("HTTPS_PROXY".to_owned(), proxy)]);
    let error = exchange_failure(subject, environment);
    assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    if subject.is_empty() {
        assert_empty_token(&error);
    } else {
        assert_proxy_failure(&error);
    }
}

#[rstest]
#[case::count_limit(256, 1, None)]
#[case::too_many(257, 1, Some("256 header fields"))]
#[case::byte_limit(1, 0xFFFD, None)]
#[case::too_large(1, 0xFFFE, Some("64 KiB"))]
#[case::combined_bytes(2, 0x7FFE, Some("64 KiB"))]
#[tokio::test]
async fn video_router_bounds_extra_headers(
    #[case] count: usize,
    #[case] bytes: usize,
    #[case] reason: Option<&str>,
) {
    let mut request = generic_request(
        r#"{"call_type":"avideo_list","args":{"custom_llm_provider":"openai","mock_response":[]}}"#,
    )
    .unwrap();
    let executor = assembled_video(&request.call_type, "https://example.invalid/v1");
    let headers = (0..count)
        .map(|index| (format!("x{index:02}"), Json::Text("x".repeat(bytes))))
        .collect();
    request
        .args
        .insert("extra_headers".to_owned(), Json::Object(headers));
    let outcome = executor.call(request).await;
    if let Some(expected) = reason {
        let Err(error) = outcome else {
            panic!("accepted oversized video headers")
        };
        let details = NativeErrorPayload::from_generic_error(&error);
        assert_eq!(details.kind, "Exception");
        assert!(details.message.contains("extra_headers"));
        assert!(details.message.contains(expected));
    } else {
        assert!(
            matches!(outcome.unwrap(), GenericOutcome::Json(Json::List(items)) if items.is_empty())
        );
    }
}

#[tokio::test]
async fn video_router_upload_strips_the_bridge_marker() {
    let response = r#"{"id":"v1","object":"video","status":"queued","model":"sora-2"}"#;
    let server = serve(reply("200 OK", &[], response), Duration::ZERO).unwrap();
    let base = format!("http://{}/v1", server.address);
    let mut request = generic_request(
        r#"{"call_type":"avideo_generation","args":{
        "model":"sora-2","custom_llm_provider":"openai","prompt":"wave","api_key":"dep",
        "_file_encoding":"base64",
        "input_reference":{"filename":"frame.png","content_type":"image/png","data_base64":"YWJj"}
    }}"#,
    )
    .unwrap();
    let executor = assembled_video(&request.call_type, &base);
    request.args.insert("api_base".to_owned(), Json::Text(base));
    executor.call(request).await.unwrap();
    let sent = server.finish().unwrap();
    assert_eq!(sent.line, "POST /v1/videos HTTP/1.1");
    assert!(sent.body.contains("frame.png"));
    assert!(sent.body.contains("abc"));
    assert!(!sent.body.contains("_file_encoding"));
}

#[tokio::test]
async fn video_list_wraps_items_and_cursors_on_http_errors() {
    let body = r#"{"data":[{"id":"v1","model":"first"},{"id":"v2","model":"last"}],
        "first_id":"start","last_id":"end","has_more":true}"#;
    let response = video_get("avideo_list", "400 Bad Request", body)
        .await
        .unwrap();
    let VideoReply::Json(page) = response else {
        panic!("expected a video list page")
    };
    let encoded = |id, model| encode_video_id_with_provider(id, "openai", Some(model));
    assert_eq!(page["data"][0]["id"], encoded("v1", "first"));
    assert_eq!(page["data"][1]["id"], encoded("v2", "last"));
    assert_eq!(page["first_id"], encoded("start", "first"));
    assert_eq!(page["last_id"], encoded("end", "last"));
    assert_eq!(page["has_more"], true);
    assert_eq!(page["_hidden_params"]["model_id"], "east");
}

#[tokio::test]
async fn video_router_validates_headers_before_decoding_files() {
    let request = generic_request(
        r#"{"call_type":"avideo_generation","args":{
        "extra_headers":{"x-test":3},"input_reference":{"data_base64":"!!!"}
    }}"#,
    )
    .unwrap();
    let executor = assembled_video(&request.call_type, "https://example.invalid/v1");
    let Err(error) = executor.call(request).await else {
        panic!("accepted a non-string header")
    };
    assert_eq!(
        error.to_string(),
        "the extra_headers argument is not a map of strings"
    );
}

#[rstest]
#[case::success("200 OK")]
#[case::error("404 Not Found")]
#[tokio::test]
async fn video_list_merges_provider_metadata(#[case] status: &str) {
    let body = r#"{"data":[],"_hidden_params":{"model_id":"original","trace":"keep","additional_headers":{"x-provider":"yes"}}}"#;
    let VideoReply::Json(page) = video_get("avideo_list", status, body).await.unwrap() else {
        panic!("expected a list page")
    };
    let hidden = &page["_hidden_params"];
    assert_eq!(hidden["model_id"], "original");
    assert_eq!(hidden["trace"], "keep");
    assert_eq!(hidden["additional_headers"]["x-provider"], "yes");
    assert_eq!(
        hidden["additional_headers"]["x-litellm-model-group"],
        "public"
    );
}

#[rstest]
#[case::non_json("plain text")]
#[case::bad_page(r#"{"data":false}"#)]
#[tokio::test]
async fn video_list_malformed_success_is_internal(#[case] body: &str) {
    let class = video_get("avideo_list", "200 OK", body).await.unwrap_err();
    assert!(matches!(class, ErrorClass::InternalServer(_)));
}

#[rstest]
#[case::input("input_reference")]
#[case::video("video")]
#[case::body("extra_body")]
#[tokio::test]
async fn video_router_bounds_body_before_base64(#[case] key: &str) {
    let mut request = generic_request(r#"{"call_type":"avideo_generation","args":{}}"#).unwrap();
    let executor = assembled_video(&request.call_type, "https://example.invalid/v1");
    let data = Json::Text("!".repeat(0x0100_0000));
    let file = Json::Object(RequestMap::from([("data_base64".to_owned(), data)]));
    request.args.insert(key.to_owned(), file);
    let Err(error) = executor.call(request).await else {
        panic!("oversized video request succeeded")
    };
    assert!(error.to_string().contains("16 MiB"), "{error}");
}

#[rstest]
#[case::accepted(15, 4096, true)]
#[case::expanded(16, 4096, false)]
#[case::exact_limit(2, 0x7FFA, true)]
#[case::over_limit(2, 0x7FFB, false)]
#[case::many_empty(22_000, 1, false)]
#[tokio::test]
async fn video_router_bounds_expanded_query(
    #[case] count: usize,
    #[case] width: usize,
    #[case] accepted: bool,
) {
    let mut request = generic_request(
        r#"{"call_type":"avideo_list","args":{"custom_llm_provider":"openai","mock_response":[]}}"#,
    )
    .unwrap();
    let executor = assembled_video(&request.call_type, "https://example.invalid/v1");
    let name = "q".repeat(width);
    let values = Json::List(vec![Json::Text(String::new()); count]);
    let query = Json::Object(RequestMap::from([(name, values)]));
    request.args.insert("extra_query".to_owned(), query);
    let answer = executor.call(request).await;
    if accepted {
        assert!(matches!(
            answer.unwrap(),
            GenericOutcome::Json(Json::List(_))
        ));
    } else {
        let Err(error) = answer else {
            panic!("expanded query exceeded its budget")
        };
        assert!(error.to_string().contains("extra_query"), "{error}");
    }
}

fn https_origin(file: &NamedTempFile) -> TlsAcceptor {
    let signer = KeyPair::generate().unwrap();
    let mut authority = CertificateParams::new(Vec::<String>::new()).unwrap();
    authority.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    authority.key_usages = vec![KeyUsagePurpose::KeyCertSign];
    fs::write(file.path(), authority.self_signed(&signer).unwrap().pem()).unwrap();
    let issuer = Issuer::from_params(&authority, &signer);
    let key = KeyPair::generate().unwrap();
    let identity = CertificateParams::new(vec!["127.0.0.1".to_owned()])
        .unwrap()
        .signed_by(&key, &issuer)
        .unwrap();
    let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
    let server = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![identity.der().clone()], private)
        .unwrap();
    TlsAcceptor::from(Arc::new(server))
}

async fn serve_content(listener: TcpListener, acceptor: TlsAcceptor) -> bool {
    let (connection, _) = listener.accept().await.unwrap();
    let Ok(mut stream) = acceptor.accept(connection).await else {
        return false;
    };
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        assert!(head.len() < 0x0001_0000);
        head.push(stream.read_u8().await.unwrap());
    }
    assert!(head.starts_with(b"GET /v1/videos/v/content HTTP/1.1"));
    stream
        .write_all(&reply("200 OK", &[], "video"))
        .await
        .unwrap();
    stream.shutdown().await.unwrap();
    true
}

fn deployment_setting<'setting>(
    source: &'setting str,
    path: &'setting str,
    environment: &mut BTreeMap<String, String>,
) -> Option<&'setting str> {
    match source {
        "global" | "unset" | "empty" => {
            environment.insert("SSL_VERIFY".to_owned(), path.to_owned());
            if source == "empty" {
                environment.insert("VIDEO_CA".to_owned(), String::new());
            }
            (source != "global").then_some("os.environ/VIDEO_CA")
        }
        "environment" | "env_false" => {
            let value = if source == "env_false" { "false" } else { path };
            environment.insert("VIDEO_CA".to_owned(), value.to_owned());
            Some("os.environ/VIDEO_CA")
        }
        "missing" | "missing_global" => {
            environment.insert("SSL_CERT_FILE".to_owned(), path.to_owned());
            if source == "missing" {
                Some("absent-video-ca.pem")
            } else {
                environment.insert("SSL_VERIFY".to_owned(), "absent-video-ca.pem".to_owned());
                None
            }
        }
        "reference_named_true" => {
            environment.insert("SSL_CERT_FILE".to_owned(), path.to_owned());
            environment.insert("VIDEO_CA".to_owned(), "true".to_owned());
            Some("os.environ/VIDEO_CA")
        }
        "literal_named_true" => {
            environment.insert("SSL_CERT_FILE".to_owned(), path.to_owned());
            Some("true")
        }
        "off" | "true" => {
            environment.insert("SSL_VERIFY".to_owned(), "false".to_owned());
            Some(source)
        }
        "false" => Some(" FaLsE "),
        "deployment" => Some(path),
        _ => panic!("unknown TLS case {source}"),
    }
}

fn content_router(base: &str, source: &str, path: &str) -> (Assembled, GenericRequest) {
    let mut environment = BTreeMap::new();
    let mut options = String::new();
    let mut args = r#""model":"public""#.to_owned();
    let ca = match source {
        "fallback" | "fallback_ref" | "collision" | "request" | "primary" => {
            environment.insert("VIDEO_CA".to_owned(), "false".to_owned());
            let value = if source == "fallback" {
                path
            } else {
                "os.environ/VIDEO_CA"
            };
            let bundle = serde_json::to_string(value).unwrap();
            let target = format!(r#"{{"model":"public","ssl_verify":{bundle}}}"#);
            let chain = format!(r#","fallbacks":[{{"initial":[{target}]}}]"#);
            if source != "primary" {
                args = r#""model":"initial","mock_testing_fallbacks":true"#.to_owned();
            }
            if source == "request" {
                args.push_str(&chain);
            } else {
                options = chain;
            }
            matches!(source, "collision" | "request" | "primary").then_some(value)
        }
        "default_ref" => {
            environment.insert("VIDEO_CA".to_owned(), "false".to_owned());
            options =
                r#","default_litellm_params":{"ssl_verify":"os.environ/VIDEO_CA"}"#.to_owned();
            None
        }
        _ => deployment_setting(source, path, &mut environment),
    };
    let router = configured_video(base, ca, &options, environment);
    let request = generic_request(&format!(
        r#"{{"call_type":"avideo_content","args":{{"video_id":"v",{args}}}}}"#
    ))
    .unwrap();
    (router, request)
}

#[rstest]
#[case::global("global", true)]
#[case::unrelated_global("global", false)]
#[case::deployment("deployment", true)]
#[case::unrelated_deployment("deployment", false)]
#[case::environment("environment", true)]
#[case::unrelated_environment("environment", false)]
#[case::fallback("fallback", true)]
#[case::unrelated_target("fallback", false)]
#[case::missing("missing", true)]
#[case::missing_global("missing_global", true)]
#[case::unrelated_fallback_ca("missing", false)]
#[case::unset_reference("unset", true)]
#[case::empty_reference("empty", true)]
#[case::off_is_a_path("off", false)]
#[case::literal_true("true", false)]
#[case::literal_false("false", true)]
#[case::literal_fallback("fallback_ref", false)]
#[case::literal_default("default_ref", false)]
#[case::resolved_false("env_false", true)]
#[case::fallback_collision("collision", false)]
#[case::unrelated_unset("unset", false)]
#[case::request_fallback("request", false)]
#[case::primary_with_literal_fallback("primary", true)]
#[tokio::test]
async fn video_credentials_verify_https(#[case] source: &str, #[case] trusted: bool) {
    let file = NamedTempFile::new().unwrap();
    let acceptor = https_origin(&file);
    if !trusted {
        let _unrelated = https_origin(&file);
    }
    verify_content(source, trusted, file, acceptor).await;
}

#[tokio::test]
async fn video_credentials_boolean_before_file_for_references_only() {
    let literal = Builder::new()
        .prefix("true")
        .rand_bytes(0)
        .tempfile_in(".")
        .unwrap();
    let literal_server = https_origin(&literal);
    let roots = NamedTempFile::new().unwrap();
    let env_server = https_origin(&roots);
    let other_roots = NamedTempFile::new().unwrap();
    fs::copy(roots.path(), other_roots.path()).unwrap();
    verify_content("reference_named_true", true, roots, env_server).await;
    verify_content(
        "reference_named_true",
        false,
        other_roots,
        literal_server.clone(),
    )
    .await;
    let unrelated = NamedTempFile::new().unwrap();
    let _other = https_origin(&unrelated);
    verify_content("literal_named_true", true, unrelated, literal_server).await;
}

async fn verify_content(source: &str, trusted: bool, file: NamedTempFile, acceptor: TlsAcceptor) {
    let path = file.path().to_str().unwrap().to_owned();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("https://{}/v1", listener.local_addr().unwrap());
    let (router, request) = content_router(&base, source, &path);
    file.close().unwrap();
    let (connected, outcome) = timeout(Duration::from_secs(10), async {
        tokio::join!(
            serve_content(listener, acceptor),
            router.generic.generic_call(request)
        )
    })
    .await
    .unwrap();
    assert_eq!(connected, trusted);
    if trusted {
        assert!(matches!(outcome.unwrap(), GenericOutcome::Bytes(data) if data == b"video"));
    } else {
        assert!(outcome.is_err());
    }
}

#[tokio::test]
async fn video_credentials_reject_unconfigured_paths() {
    let request = generic_request(
        r#"{"call_type":"avideo_content","args":{"video_id":"v","ssl_verify":"/untrusted.pem"}}"#,
    )
    .unwrap();
    let executor = assembled_video(&request.call_type, "https://example.invalid/v1");
    let Err(error) = executor.call(request).await else {
        panic!("request could choose a local CA path")
    };
    assert!(error.to_string().contains("ssl_verify"));
}

#[tokio::test]
async fn video_router_accepts_exact_body_limit_for_decoding() {
    let mut request = generic_request(r#"{"call_type":"avideo_generation","args":{
        "model":"openai/sora-2","prompt":"wave",
        "mock_response":{"object":"video","id":"video_1","status":"completed","created_at":1,"seconds":"4","model":"sora-2"},
        "input_reference":{"filename":"frame.png","content_type":"image/png"},
        "padding":""
    }}"#).unwrap();
    let executor = assembled_video(&request.call_type, "https://example.invalid/v1");
    let Some(Json::Object(file)) = request.args.get_mut("input_reference") else {
        panic!("missing input reference")
    };
    file.insert(
        "data_base64".to_owned(),
        Json::Text("YWJj".repeat(4_194_000)),
    );
    let padding = 0x0100_0000_usize
        .checked_sub(payload_bytes(&request.args))
        .unwrap();
    request
        .args
        .insert("padding".to_owned(), Json::Text("x".repeat(padding)));
    assert_eq!(payload_bytes(&request.args), 0x0100_0000);
    let GenericOutcome::Json(Json::Object(video)) = executor.call(request).await.unwrap() else {
        panic!("expected a generated video")
    };
    assert_eq!(video.get("id"), Some(&Json::Text("video_1".to_owned())));
}
