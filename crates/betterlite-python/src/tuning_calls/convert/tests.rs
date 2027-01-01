#![cfg(test)]

use std::collections::BTreeMap;
use std::ffi::CStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use betterlite_config::sections::Section as _;
use betterlite_config::sections::resource_sdk_settings::Raw;
use betterlite_core::api::fine_tuning_cancel_call::FineTuningCancelError;
use betterlite_core::api::fine_tuning_create::FineTuningCreateError;
use betterlite_core::api::fine_tuning_read::FineTuningReadError;
use betterlite_core::api::resource_sdk_settings::live_chains::LiveChainError;
use betterlite_core::api::resource_sdk_settings::timeout::TimeoutError;
use betterlite_http::error::HttpError;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::server::serve_each;
use betterlite_models::decisions::Json;
use betterlite_provider::api::fine_tuning_dispatch::error::{
    FineTuningDispatchError, ResponseOrigin, WireResponse,
};
use betterlite_provider::api::fine_tuning_dispatch::failure::TuningFailure;
use betterlite_provider::api::fine_tuning_dispatch::provider_error::provider_error;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use http::Method;
use http::header::{HeaderMap, HeaderValue};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyDict;
use pyo3::wrap_pymodule;
use rstest::rstest;
use secrecy::ExposeSecret as _;

use super::super::error::{Failure, Raised, WireError};
use super::super::register as register_tuning;
use super::SettingsWire;
use super::failures::wire_failure;
use crate::_native as native_module;
use crate::completion::register as register_completion;

fn failure_of(raised: Raised) -> Failure {
    match raised {
        Raised::Failure(failure) => *failure,
        Raised::Python(error) => panic!("expected a LiteLLM failure, got {error}"),
    }
}

fn python_error(value: Raised) -> PyErr {
    let Raised::Python(error) = value else {
        panic!("the failure is a Python error");
    };
    *error
}

#[test]
fn request_settings_take_the_environment() {
    let wire: SettingsWire =
        serde_json::from_str(r#"{"api_base":"http://call/v1"}"#).expect("the settings parse");
    let mut environment = BTreeMap::new();
    environment.insert("OPENAI_API_KEY".to_owned(), "sk-env".to_owned());
    environment.insert("OPENAI_BASE_URL".to_owned(), "http://env/v1".to_owned());
    let settings = Raw { settings: wire.raw }.convert(&environment).unwrap();
    assert_eq!(settings.api_base.as_deref(), Some("http://call/v1"));
    assert_eq!(settings.openai_base_url.as_deref(), Some("http://env/v1"));
    assert_eq!(
        settings
            .openai_api_key
            .as_ref()
            .map(|key| key.expose_secret().to_owned()),
        Some("sk-env".to_owned())
    );
}

#[test]
fn request_register_adds_the_family() {
    Python::initialize();
    Python::attach(|py| {
        let module = PyModule::new(py, "probe").unwrap();
        register_completion(&module).unwrap();
        register_tuning(&module).unwrap();
        assert!(module.hasattr("NativeTuningSession").unwrap());
        assert!(module.hasattr("NativeTuningError").unwrap());
        assert!(module.hasattr("NativeError").unwrap());
    });
}

#[test]
fn error_a_provider_class_becomes_the_failure_json() {
    let body = serde_json::from_str::<Json>(
        r#"{"error":{"message":"slow down","type":"rate_limit","param":null,"code":"429"}}"#,
    )
    .unwrap();
    let headers = BTreeMap::from([("retry-after".to_owned(), "1".to_owned())]);
    let failure = failure_of(wire_failure(WireError::Dispatch(
        FineTuningDispatchError::Provider {
            origin: ResponseOrigin::Sdk,
            wire: Box::default(),
            status: 429,
            body: body.clone(),
            headers: headers.clone(),
        },
    )));
    assert_eq!(failure.kind, "RateLimitError");
    assert_eq!(failure.status_code, Some(429));
    assert_eq!(failure.message, "slow down");
    assert_eq!(failure.body, Some(body));
    assert_eq!(failure.headers, headers);
    assert_eq!(failure.response_headers, Some(headers));
    let sdk = failure.sdk_body.unwrap();
    assert_eq!(sdk.get("type"), Some(&Json::Text("rate_limit".to_owned())));
}

#[test]
fn error_an_unsupported_provider_keeps_its_provider_and_model() {
    let failure = failure_of(Raised::from(TuningFailure::Create(
        FineTuningCreateError::Unsupported {
            provider: "bedrock".to_owned(),
        },
    )));
    assert_eq!(failure.kind, "BadRequestError");
    assert_eq!(failure.status_code, Some(400));
    assert_eq!(failure.model.as_deref(), Some("n/a"));
    assert_eq!(failure.llm_provider.as_deref(), Some("bedrock"));
    assert_eq!(
        failure.body,
        Some(Json::Text("Unsupported provider".to_owned()))
    );
}

#[test]
fn error_a_client_failure_is_an_exception() {
    let failure = failure_of(wire_failure(WireError::Client {
        source: HttpError::Required {
            field_name: "api_base".to_owned(),
        },
    }));
    assert_eq!(failure.kind, "Exception");
    assert_eq!(failure.status_code, None);
    assert!(
        failure
            .message
            .starts_with("the outbound http client could not be built")
    );
}

#[test]
fn error_value_errors_stay_python_value_errors() {
    Python::initialize();
    Python::attach(|py| {
        let base = python_error(wire_failure(WireError::Dispatch(
            FineTuningDispatchError::MissingAzureBase,
        )));
        assert!(base.is_instance_of::<PyValueError>(py));
        let job_id = python_error(wire_failure(WireError::Dispatch(
            FineTuningDispatchError::JobId(HttpError::Required {
                field_name: "job_id".to_owned(),
            }),
        )));
        assert!(job_id.is_instance_of::<PyValueError>(py));
        let timeout = python_error(Raised::from(TuningFailure::Cancel(
            FineTuningCancelError::Timeout(TimeoutError::NonFinite),
        )));
        assert!(timeout.is_instance_of::<PyValueError>(py));
    });
}

#[rstest]
#[case::create(|error| TuningFailure::Create(FineTuningCreateError::Secret(error)))]
#[case::read(|error| TuningFailure::Read(FineTuningReadError::Secret(error)))]
#[case::cancel(|error| TuningFailure::Cancel(FineTuningCancelError::Secret(error)))]
fn lookup_failure_is_an_exception(#[case] wrap: fn(LiveChainError) -> TuningFailure) {
    let error = LiveChainError::Lookup {
        name: "AZURE_API_KEY",
        source: SecretLookupError::EnvironmentVariableMissing {
            name: "private-detail".to_owned(),
        },
    };
    let failure = failure_of(Raised::from(wrap(error)));
    assert_eq!(failure.kind, "Exception");
    assert_eq!(failure.status_code, None);
    assert_eq!(failure.body, None);
    assert!(failure.message.contains("AZURE_API_KEY"));
    assert!(!failure.message.contains("private-detail"));
}

const REBUILD: &CStr = c"import json
import os
import sys
from unittest import TestCase
from unittest.mock import patch

with (
    patch.dict(os.environ, {'LITELLM_MODE': 'PRODUCTION'}, clear=True),
    patch.dict(sys.modules, {'betterlite._native': native}),
    patch.object(sys, 'path', [*paths, *sys.path]),
):
    from betterlite.exceptions import APIError, AuthenticationError, BadRequestError, InternalServerError, RateLimitError
    check = TestCase()
    status, data = reply
    text = data.decode(errors='replace')
    expected = {503: APIError, 400: BadRequestError, 401: AuthenticationError, 502: InternalServerError, 429: RateLimitError}
    with check.assertRaises(expected[status]) as raised:
        fail(status, data)
    error = raised.exception
    check.assertIsInstance(error.__cause__, native.NativeTuningError)
    messages = f'{error} {error.__cause__}'
    check.assertNotIn('private-cookie', messages)
    check.assertNotIn('private-value', messages)
    check.assertNotIn('private%26value', messages)
    check.assertEqual(error.status_code, status)
    check.assertEqual(error.response.status_code, status)
    check.assertEqual(error.response.headers['x-request-id'], 'vertex-42')
    check.assertEqual(error.response.headers['set-cookie'], 'REDACTED')
    check.assertNotIn('private-value', str(error.response.headers))
    if status == 401:
        check.assertEqual(error.response.headers['location'], '/errors?next=*****&retry=1')
        check.assertEqual(error.response.headers['content-location'], '/errors?next=*****&retry=1')
        check.assertEqual(error.response.headers['x-callback'], '*****')
        challenge = 'Bearer AUTHORIZATION_URI=\"https://login.example/tenant\", scope=\"fine_tuning\"'
        check.assertEqual(error.response.headers['www-authenticate'], challenge)
    else:
        check.assertEqual(error.response.headers['location'], '/errors?accessToken=*****&bearer%54%6F%6B%65%6E=*****&next=*****&retry=1')
    check.assertIs(error.request, error.response.request)
    check.assertEqual(error.request.method, 'GET' if status == 429 else 'POST')
    content = text.replace('\"private-value\"', 'private-value').replace('private-value', '[REDACTED_API_KEY]')
    if 'api_key' in text or 'idToken' in text or 'bearerToken' in text or 'accessToken' in text or 'cost_api_token' in text:
        content = text.replace('private-value', 'REDACTED')
    if text.startswith(('invalid api_key_value=', 'invalid cost_api_token=')):
        content = text.replace('private-value', '*****')
    if text.startswith('/errors?next='):
        content = '/errors?next=*****&retry=1'
    if text.startswith('/callback?'):
        content = '*****'
    if data.startswith(b'\\xef\\xbb\\xbf'):
        content = 'REDACTED'
    if status == 503 and text.startswith('{') and 'invalid key=' in text:
        masked = {'error': {'message': 'invalid key=[REDACTED_API_KEY]&retry=1'}}
        content = json.dumps(masked, separators=(',', ':'))
    check.assertNotIn(b'private-value', error.response.content)
    check.assertEqual(error.response.content, content.encode())
    if status == 503:
        check.assertEqual(error.request.url, 'https://us-central1-aiplatform.googleapis.com/v1/projects/p1/locations/us-central1/tuningJobs?key=[REDACTED_API_KEY]&apiKey=*****&s%69G=*****&Signature=*****&cost_api_token=*****&input_cost_per_token=1')
        check.assertNotIn('content-encoding', error.response.headers)
        check.assertEqual(int(error.response.headers.get('content-length', 0)), len(content.encode()))
    if status == 429:
        check.assertEqual(error.request.url, 'https://api.openai.com/v1/fine_tuning/jobs/ft-1')
    if status == 400:
        check.assertEqual(error.body, json.loads(text)['error'])
        check.assertEqual(error.param, 'training_file')
    elif status == 503:
        check.assertIsNone(error.param)
        if text.startswith('{'):
            check.assertEqual(error.body, json.loads(content))
    else:
        check.assertEqual((error.type, error.code, error.param), (None, None, None))
        expected_body = json.loads(text)['error'] if text.startswith('{') else text
        check.assertEqual(error.body, expected_body)
";

// Nextest may start before the oracle installs the wheel's Python dependencies.
fn oracle_packages() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tools/oracle/litellm");
    let lock = fs::File::open(root.join("uv.lock")).unwrap();
    lock.lock().unwrap();
    let version = fs::read_to_string(root.join(".python-version")).unwrap();
    let packages = root.join(format!(".venv/lib/python{}/site-packages", version.trim()));
    if packages.join("pydantic_core").is_dir() {
        return packages;
    }
    #[cfg(target_os = "linux")]
    let mut command = Command::new("setpriv");
    #[cfg(target_os = "linux")]
    command.args(["--pdeathsig", "KILL", "--", "uv"]);
    #[cfg(not(target_os = "linux"))]
    let mut command = Command::new("uv");
    let status = command
        .args(["sync", "--locked", "--inexact"])
        .current_dir(root)
        .status()
        .unwrap();
    assert!(status.success(), "install Python dependencies: {status}");
    packages
}

#[pyfunction]
fn fail(status: u16, data: &[u8]) -> PyResult<()> {
    let failure = provider_failure(status, data);
    let cause = if status == 429 {
        TuningFailure::Read(FineTuningReadError::Dispatch(failure))
    } else {
        TuningFailure::Create(FineTuningCreateError::Dispatch(failure))
    };
    Err(Raised::from(cause).into_pyerr())
}

fn provider_failure(status: u16, data: &[u8]) -> FineTuningDispatchError {
    let mut headers = HeaderMap::new();
    let cookie = HeaderValue::from_static("session=private-cookie");
    headers.insert("set-cookie", cookie);
    headers.insert("x-request-id", HeaderValue::from_static("vertex-42"));
    let location = if status == 401 {
        let challenge =
            r#"Bearer AUTHORIZATION_URI="https://login.example/tenant", scope="fine_tuning""#;
        headers.insert("www-authenticate", HeaderValue::from_static(challenge));
        let callback = "/errors?next=%2Fcallback%23https%3A%2F%2Fuser%3Aprivate%26value%40login.example%2F&retry=1";
        headers.insert("content-location", HeaderValue::from_static(callback));
        let bare = "/callback?https://user:private-value=%40login.example/";
        headers.insert("x-callback", HeaderValue::from_static(bare));
        "/errors?next=%2Fcallback%3Fhttps%3A%2F%2Fuser%3Aprivate-value%40login.example%2F&retry=1"
    } else {
        "/errors?accessToken=private-value&bearer%54%6F%6B%65%6E=private-value&next=%2Fcallback%3FaccessToken%3Dprivate-value&retry=1"
    };
    headers.insert("location", HeaderValue::from_static(location));
    headers.insert("content-length", HeaderValue::from(data.len()));
    headers.insert("content-encoding", HeaderValue::from_static("gzip"));
    let response = UpstreamResponse {
        status,
        headers,
        body: data.to_vec(),
    };
    let (origin, wire) = outbound(status);
    let failure = provider_error(&response, origin, wire);
    assert!(!format!("{failure:?}").contains("private-value"));
    failure
}

fn outbound(status: u16) -> (ResponseOrigin, WireResponse) {
    let (origin, method, url) = match status {
        503 => (
            ResponseOrigin::Vertex,
            Method::POST,
            "https://us-central1-aiplatform.googleapis.com/v1/projects/p1/locations/us-central1/tuningJobs?key=private-value&apiKey=private-value&s%69G=private-value&Signature=private-value&cost_api_token=private-value&input_cost_per_token=1",
        ),
        429 => (
            ResponseOrigin::Sdk,
            Method::GET,
            "https://api.openai.com/v1/fine_tuning/jobs/ft-1",
        ),
        _ => (
            ResponseOrigin::Sdk,
            Method::POST,
            "https://api.openai.com/v1/fine_tuning/jobs",
        ),
    };
    let wire = WireResponse::from(&OutboundRequest {
        method,
        url: url.parse().unwrap(),
        query: Vec::new(),
        headers: HeaderMap::new(),
        body: RequestBody::Empty,
        deadline: Duration::ZERO,
    });
    (origin, wire)
}

#[rstest]
#[case::vertex_json(503, r#"{"param": "ignored", "error": {"message": "try later"}}"#)]
#[case::vertex_text(503, "busy")]
#[case::vertex_suffix(503, "invalid api_key_value=private-value")]
#[case::vertex_cost_token(503, "invalid cost_api_token=private-value")]
#[case::vertex_callback(
    503,
    "/errors?next=%2Fcallback%23https%3A%2F%2Fuser%3Aprivate%26value%40login.example%2F&retry=1"
)]
#[case::vertex_bare(503, "/callback?https://user:private-value=%40login.example/")]
#[case::vertex_pricing(
    503,
    r#"{"input_cost_per_audio_token_priority":0.002,"input_cost_per_token_above_32k_tokens":0.005,"cost_api_token":"private-value"}"#
)]
#[case::vertex_member(503, r#"{"?key=private-value":"denied"}"#)]
#[case::vertex_repeated(503, r#"{"message":"key=private-value","message":"denied"}"#)]
#[case::vertex_identity(503, r#"{"error":{"idToken":"private-value"}}"#)]
#[case::openai_challenge(401, "unauthorized")]
#[case::vertex_diagnostics(503, r#"{"promptTokenCount":17,"accessToken":"private-value"}"#)]
#[case::vertex_bearer(503, r#"{"error":{"bearerToken":"private-value"}}"#)]
#[case::vertex_credentials(503, r#"{"error":{"api_key":"private-value","message":"denied"}}"#)]
#[case::vertex_duplicate_credentials(
    503,
    r#"{"detail":[{"api_key":"private-value","api_key":"private-value"}]}"#
)]
#[case::vertex_empty(503, "")]
#[case::vertex_quoted(503, r#"invalid key="private-value"&retry=1"#)]
#[case::vertex_escaped(
    503,
    r#"{"error":{"message":"invalid key=\"private-value\"&retry=1"}}"#
)]
#[case::openai_retrieve(429, "slow down")]
#[case::openai_credentials(502, r#"{"error":"unavailable","api_key":"private-value"}"#)]
#[case::vertex_key(503, "https://vertex.test/?key=private-value&retry=1")]
#[case::openai_file(
    400,
    r#"{"error":{"message":"bad file","param":"training_file"}, "trace":12}"#
)]
#[case::openai_gateway(502, "bad gateway")]
#[case::openai_text_field(502, r#"{"error":"bad gateway","code":"ignored"}"#)]
#[case::openai_null_field(429, r#"{"error":null,"param":"ignored"}"#)]
fn vertex_503_rebuilds_the_python_exception_with_its_response(
    #[case] status: u16,
    #[case] text: &str,
) {
    run_python(REBUILD, (status, text.as_bytes()));
}

#[rstest]
#[case::marked(b"\xef\xbb\xbf{\"api_key\":\"private-value\",\"detail\":\"\xff\"}")]
#[case::nonbreaking(b"\xef\xbb\xbf\xc2\xa0{\"api_key\":\"private-value\",\"detail\":\"\xff\"}")]
fn vertex_hides_invalid_bom_json(#[case] body: &[u8]) {
    run_python(REBUILD, (503, body));
}

fn run_python(script: &CStr, fixture: (u16, &[u8])) {
    let packages = oracle_packages();
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("python");
    Python::initialize();
    Python::attach(|py| {
        let globals = PyDict::new(py);
        let native = wrap_pymodule!(native_module)(py);
        let trigger = wrap_pyfunction!(fail, py).unwrap();
        let paths = (source.to_str().unwrap(), packages.to_str().unwrap());
        globals.set_item("paths", paths).unwrap();
        globals.set_item("reply", fixture).unwrap();
        globals.set_item("native", native).unwrap();
        globals.set_item("fail", trigger).unwrap();
        py.run(script, Some(&globals), None).unwrap();
    });
}

const REDIRECT: &CStr = c"import json
import os
import sys
from unittest import TestCase
from unittest.mock import patch

with (
    patch.dict(os.environ, {'LITELLM_MODE': 'PRODUCTION'}, clear=True),
    patch.dict(sys.modules, {'betterlite._native': native}),
    patch.object(sys, 'path', [*paths, *sys.path]),
):
    from betterlite.exceptions import PermissionDeniedError
    check = TestCase()
    status, address = reply
    origin = address.decode()
    body = {
        'call': {'model': 'gpt-4o-mini', 'training_file': 'file_train'},
        'settings': {'api_base': origin + '/v1', 'api_key': 'sk-test'},
    }
    session = native.NativeTuningSession()
    with check.assertRaises(PermissionDeniedError) as raised:
        session.create(json.dumps(body), [])
    error = raised.exception
    check.assertEqual(error.status_code, status)
    check.assertEqual(error.response.status_code, status)
    check.assertIs(error.request, error.response.request)
    check.assertEqual(error.request.method, 'GET')
    check.assertEqual(error.response.request.method, 'GET')
    expected = origin + '/errors/provider?apiKey=*****&s%69g=*****'
    check.assertEqual(error.request.url, expected)
    check.assertEqual(error.response.request.url, expected)
    check.assertNotIn('private-value', str(error.__cause__))
";

#[test]
fn redirected_create_rebuilds_both_python_requests_from_the_final_get() {
    let path = "/errors/provider?apiKey=private-value&s%69g=private-value";
    let upstream = serve_each(vec![
        reply("303 See Other", &[("location", path)], ""),
        reply(
            "403 Forbidden",
            &[("content-type", "application/json")],
            r#"{"error":{"message":"denied"}}"#,
        ),
    ])
    .unwrap();
    let origin = format!("http://{}", upstream.address);
    run_python(REDIRECT, (403, origin.as_bytes()));
    let calls = upstream.finish().unwrap();
    let [first, last] = calls.as_slice() else {
        panic!("expected one redirect");
    };
    assert_eq!(first.line, "POST /v1/fine_tuning/jobs HTTP/1.1");
    assert_eq!(last.line, format!("GET {path} HTTP/1.1"));
    assert!(last.body.is_empty());
}
