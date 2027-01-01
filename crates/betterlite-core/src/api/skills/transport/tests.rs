#![cfg(test)]

use std::collections::BTreeMap;
use std::mem::take;
use std::net::TcpListener;
use std::str::from_utf8;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_anthropic::credentials::AnthropicSettings;
use betterlite_anthropic::skills::config::AnthropicSkillsConfig;
use betterlite_anthropic::skills::wire::CreateSkillRequest;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::multipart::MultipartPart;
use betterlite_http::proxy::outbound::RequestBody;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_models::decisions::Json;
use betterlite_test_ports::refused_port::RefusedPort;
use http::header::{CONTENT_TYPE, HeaderMap, HeaderValue};
use indexmap::IndexMap;

use super::create::create_body;
use super::{
    GET_SKILLS_TIMEOUT, HttpSkills, SkillFile, SkillFileError, SkillFileSource, ensure_success,
    transport_failure,
};
use crate::api::skills::create::handler::CreateSkillHttpRequest;
use crate::api::skills::get_delete::handler::{
    SkillHttpRequest, SkillsHandlerError, SkillsHttpHandler as _,
};

fn config() -> AnthropicSkillsConfig {
    AnthropicSkillsConfig {
        settings: AnthropicSettings::default(),
    }
}

fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

fn create_request<'request>(
    body: &'request CreateSkillRequest,
    config: &'request AnthropicSkillsConfig,
) -> CreateSkillHttpRequest<'request> {
    let mut headers = HeaderMap::new();
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    CreateSkillHttpRequest {
        url: "https://example.test/v1/skills".to_owned(),
        headers,
        timeout: Duration::from_secs(5),
        body,
        config,
        custom_llm_provider: "anthropic",
    }
}

fn provider(error: SkillsHandlerError) -> (u16, String, bool) {
    let SkillsHandlerError::Provider {
        status_code,
        message,
        status_code_is_synthesized,
        ..
    } = error
    else {
        panic!("a provider failure is what the transport reports");
    };
    (status_code, message, status_code_is_synthesized)
}

struct TestFiles {
    blobs: Mutex<Vec<Vec<u8>>>,
}

impl TestFiles {
    fn new(blobs: Vec<Vec<u8>>) -> Self {
        Self {
            blobs: Mutex::new(blobs),
        }
    }
}

impl SkillFileSource for TestFiles {
    fn resolve(&self, provider: &str, items: &[Json]) -> Result<Vec<SkillFile>, SkillFileError> {
        if provider != "anthropic" {
            return Err(SkillFileError);
        }
        let mut blobs = self.blobs.lock().map_err(|_poisoned| SkillFileError)?;
        let mut files = Vec::new();
        for item in items {
            let Json::Object(marker) = item else {
                return Err(SkillFileError);
            };
            let Some(Json::Object(entry)) = marker.get("$file") else {
                return Err(SkillFileError);
            };
            let Some(Json::Text(name)) = entry.get("name") else {
                return Err(SkillFileError);
            };
            let Some(Json::Number(index)) = entry.get("blob") else {
                return Err(SkillFileError);
            };
            let Some(position) = index.as_u64().and_then(|value| usize::try_from(value).ok())
            else {
                return Err(SkillFileError);
            };
            let Some(blob) = blobs.get_mut(position) else {
                return Err(SkillFileError);
            };
            files.push(SkillFile {
                name: name.clone(),
                content_type: None,
                bytes: take(blob),
            });
        }
        drop(blobs);
        Ok(files)
    }
}

struct RefusingFiles;

impl SkillFileSource for RefusingFiles {
    fn resolve(&self, _provider: &str, _items: &[Json]) -> Result<Vec<SkillFile>, SkillFileError> {
        Err(SkillFileError)
    }
}

#[test]
fn create_without_files_sends_json() {
    let request = CreateSkillRequest {
        display_title: Some("T".to_owned()),
        files: None,
        extra: IndexMap::new(),
    };
    let settings = config();
    let http_request = create_request(&request, &settings);
    let files = TestFiles::new(Vec::new());
    let (headers, body) = create_body(&http_request, &files).unwrap();
    let RequestBody::Json(encoded) = body else {
        panic!("a create without files is a JSON body");
    };
    assert_eq!(
        String::from_utf8(encoded).unwrap(),
        r#"{"display_title":"T"}"#
    );
    assert_eq!(
        headers.get(CONTENT_TYPE).unwrap().to_str().unwrap(),
        "application/json"
    );
}

#[test]
fn create_with_an_empty_file_list_sends_json() {
    let request = CreateSkillRequest {
        display_title: Some("T".to_owned()),
        files: Some(Vec::new()),
        extra: IndexMap::new(),
    };
    let settings = config();
    let http_request = create_request(&request, &settings);
    let files = TestFiles::new(Vec::new());
    let (_, body) = create_body(&http_request, &files).unwrap();
    let RequestBody::Json(encoded) = body else {
        panic!("an empty file list is still a JSON body");
    };
    assert_eq!(
        String::from_utf8(encoded).unwrap(),
        r#"{"display_title":"T","files":[]}"#
    );
}

// The multipart body a create with two files assembles: its fields first, then one part per file.
fn multipart_create() -> (HeaderMap, Vec<MultipartPart>) {
    let request: CreateSkillRequest = serde_json::from_str(
        r#"{"display_title":"T","description":"D","flag":true,"count":3,"nothing":null,"nested":{"k":1},"list":[1],"files":[{"$file":{"name":"a.pdf","blob":0}},{"$file":{"name":"noext","blob":1}}]}"#,
    )
    .unwrap();
    let settings = config();
    let http_request = create_request(&request, &settings);
    let files = TestFiles::new(vec![b"one".to_vec(), b"two".to_vec()]);
    let (headers, body) = create_body(&http_request, &files).unwrap();
    let RequestBody::Multipart { parts, .. } = body else {
        panic!("files make a multipart body");
    };
    (headers, parts)
}

#[test]
fn create_with_files_sends_multipart_parts_in_order() {
    let (headers, parts) = multipart_create();
    assert!(headers.get(CONTENT_TYPE).is_none());
    let names: Vec<&str> = parts.iter().map(|part| part.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "display_title",
            "description",
            "flag",
            "count",
            "nothing",
            "nested",
            "list",
            "files[]",
            "files[]",
        ]
    );
    let texts: Vec<&str> = parts
        .iter()
        .take(7)
        .map(|part| from_utf8(&part.data).unwrap())
        .collect();
    assert_eq!(texts, ["T", "D", "true", "3", "", r#"{"k":1}"#, "[1]"]);
    assert_eq!(parts[7].file_name.as_deref(), Some("a.pdf"));
    assert_eq!(parts[7].content_type.as_deref(), Some("application/pdf"));
    assert_eq!(parts[7].data, b"one");
    assert_eq!(parts[8].file_name.as_deref(), Some("noext"));
    assert_eq!(
        parts[8].content_type.as_deref(),
        Some("application/octet-stream")
    );
    assert_eq!(parts[8].data, b"two");
}

#[test]
fn a_file_source_error_is_a_bad_request() {
    let request: CreateSkillRequest = serde_json::from_str(
        r#"{"display_title":"T","files":[{"$file":{"name":"a.pdf","blob":0}}]}"#,
    )
    .unwrap();
    let settings = config();
    let http_request = create_request(&request, &settings);
    let error = create_body(&http_request, &RefusingFiles).unwrap_err();
    let (status_code, message, synthesized) = provider(error);
    assert_eq!(status_code, 400);
    assert!(!synthesized);
    assert_eq!(message, "the files field does not have the declared type");
}

#[test]
fn a_success_status_is_ok() {
    let response = UpstreamResponse {
        status: 200,
        headers: HeaderMap::new(),
        body: Vec::new(),
    };
    ensure_success(&response, &config()).unwrap();
}

#[test]
fn an_error_status_is_the_providers_error() {
    let response = UpstreamResponse {
        status: 404,
        headers: HeaderMap::new(),
        body: br#"{"error":"missing"}"#.to_vec(),
    };
    let error = ensure_success(&response, &config()).err().unwrap();
    let (status_code, message, synthesized) = provider(error);
    assert_eq!(status_code, 404);
    assert!(!synthesized);
    assert!(message.contains("missing"), "{message}");
}

#[test]
fn an_error_joins_repeated_headers_and_debug_hides_their_values() {
    let mut headers = HeaderMap::new();
    headers.append("set-cookie", HeaderValue::from_static("a=first-secret"));
    headers.append("set-cookie", HeaderValue::from_static("b=second-secret"));
    headers.insert(
        "x-request-id",
        HeaderValue::from_bytes(b"req-\xe9").unwrap(),
    );
    // one value that is not UTF-8 makes httpx read every value as ISO-8859-1, this UTF-8 one included
    headers.insert("x-region", HeaderValue::from_bytes(b"\xc3\xa9u").unwrap());
    let response = UpstreamResponse {
        status: 429,
        headers,
        body: br#"{"error":"slow"}"#.to_vec(),
    };
    let error = ensure_success(&response, &config()).err().unwrap();
    let shown = format!("{error:?}");
    assert!(!shown.contains("secret"), "{shown}");
    assert!(shown.contains("set-cookie"), "{shown}");
    let (unheaded, kept) = error.without_headers();
    assert_eq!(kept.0["set-cookie"], "a=first-secret, b=second-secret");
    assert_eq!(kept.0["x-request-id"], "req-\u{e9}");
    assert_eq!(kept.0["x-region"], "\u{c3}\u{a9}u");
    assert_eq!(provider(unheaded).0, 429);
}

#[test]
fn a_non_timeout_error_is_a_server_error_whatever_the_handler() {
    let error = transport_failure(
        &TransportError::HeadersTooLarge { limit: 4 },
        Duration::from_secs(30),
        Some(408_u16),
    );
    let (status_code, _, synthesized) = provider(error);
    assert_eq!(status_code, 500);
    assert!(synthesized);
}

#[test]
fn an_error_without_a_timeout_status_is_a_server_error() {
    let error = transport_failure(&TransportError::Closed, GET_SKILLS_TIMEOUT, None);
    let (status_code, _, synthesized) = provider(error);
    assert_eq!(status_code, 500);
    assert!(synthesized);
}

#[tokio::test]
async fn a_refused_connection_is_a_server_error() {
    let refused = RefusedPort::bind().unwrap();
    let port = refused.address.port();
    let settings = config();
    let http = HttpSkills::new(client());
    let outcome = http
        .delete_skill(SkillHttpRequest {
            url: format!("http://127.0.0.1:{port}/v1/skills/s"),
            headers: HeaderMap::new(),
            timeout: Duration::from_millis(100),
            config: &settings,
            custom_llm_provider: "anthropic",
        })
        .await;
    let (status_code, message, synthesized) = provider(outcome.err().unwrap());
    assert_eq!(status_code, 500);
    assert!(synthesized);
    assert!(
        message.contains("the connection could not be made"),
        "{message}"
    );
}

#[tokio::test]
async fn a_delete_deadline_is_the_handlers_timeout_error() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let settings = config();
    let http = HttpSkills::new(client());
    let outcome = http
        .delete_skill(SkillHttpRequest {
            url: format!("http://127.0.0.1:{port}/v1/skills/s"),
            headers: HeaderMap::new(),
            timeout: Duration::from_millis(100),
            config: &settings,
            custom_llm_provider: "anthropic",
        })
        .await;
    let (status_code, message, synthesized) = provider(outcome.err().unwrap());
    assert_eq!(status_code, 408);
    assert!(!synthesized);
    assert_eq!(message, "Connection timed out after 0.1 seconds.");
}
