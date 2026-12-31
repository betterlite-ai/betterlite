#![cfg(test)]

mod dispatch;
mod failure;
mod vertex;

use std::time::Duration;

use betterlite_core::api::fine_tuning_cancel_call::{
    AzureFineTuningCancel, FineTuningCancelValues, OpenAiFineTuningCancel,
};
use betterlite_core::api::fine_tuning_create::{AzureCreateCall, OpenAiCreateCall};
use betterlite_core::api::fine_tuning_read::{
    AzureReadCall, OpenAiReadCall, ReadOperation, ReadValues,
};
use betterlite_core::api::resource_sdk_settings::timeout::{FineTuningTimeout, StructuredTimeout};
use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::{OutboundRequest, RequestBody};
use betterlite_models::decisions::Json;
use betterlite_openai::fine_tuning::job::FineTuneCreate;
use http::Method;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use rstest::rstest;
use secrecy::SecretString;

use super::error::{FineTuningDispatchError, ResponseOrigin, WireResponse};
use super::provider_error::{error_message, provider_error, response_headers};
use super::requests::{WireCall, create_body, deadline, request_for};

fn openai_timeout() -> FineTuningTimeout {
    FineTuningTimeout::Seconds(30.0)
}

fn data() -> FineTuneCreate {
    serde_json::from_str(
        r#"{"model":"gpt-4o-mini","training_file":"file-abc","hyperparameters":{"n_epochs":2},"seed":0,"suffix":"trial"}"#,
    )
    .expect("the sample record parses")
}

fn request_of(call: WireCall<'_>) -> OutboundRequest {
    request_for(call, None).expect("the request builds").0
}

fn flag_of(call: WireCall<'_>) -> bool {
    request_for(call, None).expect("the request builds").1
}

fn openai_create() -> OpenAiCreateCall {
    OpenAiCreateCall {
        is_async: false,
        data: data(),
        api_base: "http://127.0.0.1:9/v1/".to_owned(),
        api_key: Some(SecretString::from("sk-test")),
        api_version: None,
        organization: Some("org-1".to_owned()),
        timeout: openai_timeout(),
        max_retries: None,
    }
}

fn azure_create() -> AzureCreateCall {
    AzureCreateCall {
        is_async: false,
        data: data(),
        api_base: Some("https://example.openai.azure.com".to_owned()),
        api_key: Some(SecretString::from("sk-azure")),
        api_version: None,
        organization: Some("org-1".to_owned()),
        timeout: openai_timeout(),
        max_retries: None,
    }
}

fn header(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

fn json_body(request: &OutboundRequest) -> Json {
    let RequestBody::Json(bytes) = &request.body else {
        panic!("the request carries a JSON body")
    };
    serde_json::from_slice(bytes).expect("the request body is JSON")
}

fn body_of(bytes: &[u8]) -> Json {
    serde_json::from_slice(bytes).expect("the request body is JSON")
}

fn field<'body>(body: &'body Json, name: &str) -> &'body Json {
    let Json::Object(fields) = body else {
        panic!("the body is not an object")
    };
    fields.get(name).expect("the body holds the field")
}

#[test]
fn request_openai_create_writes_the_sdk_wire() {
    let request = request_of(WireCall::OpenAiCreate(&openai_create()));
    assert_eq!(request.method, Method::POST);
    assert_eq!(
        request.url.as_str(),
        "http://127.0.0.1:9/v1/fine_tuning/jobs"
    );
    assert!(request.query.is_empty());
    assert_eq!(
        header(&request.headers, "authorization").as_deref(),
        Some("Bearer sk-test")
    );
    assert_eq!(
        header(&request.headers, "openai-organization").as_deref(),
        Some("org-1")
    );
    assert_eq!(
        header(&request.headers, "content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(
        header(&request.headers, "accept").as_deref(),
        Some("application/json")
    );
    assert_eq!(request.deadline, Duration::from_secs(30));
    assert_eq!(
        json_body(&request),
        serde_json::from_str::<Json>(
            r#"{"model":"gpt-4o-mini","training_file":"file-abc","hyperparameters":{"n_epochs":2},"seed":0,"suffix":"trial"}"#
        )
        .unwrap()
    );
}

#[test]
fn request_create_body_flattens_extra_body() {
    let mut record = data();
    record.extra.insert(
        "extra_body".to_owned(),
        serde_json::from_str(r#"{"trainingType": 5}"#).expect("the extra body parses"),
    );
    let body = body_of(&create_body(&record, false, None).unwrap());
    assert_eq!(
        field(&body, "trainingType"),
        &serde_json::from_str::<Json>("5").unwrap()
    );
    let Json::Object(fields) = &body else {
        panic!("the body is not an object")
    };
    assert!(!fields.contains_key("extra_body"));
}

#[test]
fn request_create_body_keeps_the_integration_texts() {
    let integrations = vec![
        Json::Text("wandb".to_owned()),
        Json::Text("tensorboard".to_owned()),
    ];
    let body = body_of(&create_body(&data(), false, Some(&integrations)).unwrap());
    let Json::Object(fields) = &body else {
        panic!("the body is not an object")
    };
    assert_eq!(fields.get("integrations"), Some(&Json::List(integrations)));
}

#[test]
fn request_extra_body_overwrites_the_integrations_field() {
    let mut record = data();
    record.extra.insert(
        "extra_body".to_owned(),
        serde_json::from_str(r#"{"integrations": []}"#).expect("the extra body parses"),
    );
    let integrations = vec![Json::Text("wandb".to_owned())];
    let body = body_of(&create_body(&record, false, Some(&integrations)).unwrap());
    let Json::Object(fields) = &body else {
        panic!("the body is not an object")
    };
    assert_eq!(fields.get("integrations"), Some(&Json::List(Vec::new())));
}

#[test]
fn request_azure_create_defaults_the_training_type() {
    let body = body_of(&create_body(&data(), true, None).unwrap());
    assert_eq!(
        field(&body, "trainingType"),
        &serde_json::from_str::<Json>("1").unwrap()
    );
}

#[test]
fn request_azure_create_uses_the_api_key_header() {
    let request = request_of(WireCall::AzureCreate(&azure_create()));
    assert_eq!(
        request.url.as_str(),
        "https://example.openai.azure.com/openai/fine_tuning/jobs"
    );
    assert_eq!(
        request.query,
        vec![("api-version".to_owned(), "2025-02-01-preview".to_owned())]
    );
    assert_eq!(
        header(&request.headers, "api-key").as_deref(),
        Some("sk-azure")
    );
    assert_eq!(
        header(&request.headers, "accept").as_deref(),
        Some("application/json")
    );
    assert_eq!(header(&request.headers, "authorization"), None);
}

#[rstest]
#[case::v1("v1")]
#[case::latest("latest")]
#[case::preview("preview")]
fn request_azure_create_v1_uses_a_bearer_token(#[case] version: &str) {
    let mut call = azure_create();
    call.api_version = Some(version.to_owned());
    let request = request_of(WireCall::AzureCreate(&call));
    assert_eq!(
        request.url.as_str(),
        "https://example.openai.azure.com/openai/v1/fine_tuning/jobs"
    );
    assert!(request.query.is_empty());
    assert_eq!(
        header(&request.headers, "authorization").as_deref(),
        Some("Bearer sk-azure")
    );
    assert_eq!(header(&request.headers, "api-key"), None);
}

#[test]
fn request_azure_create_matches_v1_versions_case_sensitively() {
    let mut call = azure_create();
    call.api_version = Some("V1".to_owned());
    let request = request_of(WireCall::AzureCreate(&call));
    assert_eq!(
        request.url.as_str(),
        "https://example.openai.azure.com/openai/fine_tuning/jobs"
    );
    assert_eq!(
        request.query,
        vec![("api-version".to_owned(), "V1".to_owned())]
    );
    assert_eq!(
        header(&request.headers, "api-key").as_deref(),
        Some("sk-azure")
    );
    assert_eq!(header(&request.headers, "authorization"), None);
}

#[test]
fn request_azure_create_keeps_a_deployments_base() {
    let mut call = azure_create();
    call.api_base = Some("https://example.openai.azure.com/openai/deployments/deploy/".to_owned());
    let request = request_of(WireCall::AzureCreate(&call));
    assert_eq!(
        request.url.as_str(),
        "https://example.openai.azure.com/openai/deployments/deploy/fine_tuning/jobs"
    );
}

#[test]
fn request_azure_create_reads_an_empty_version_as_absent() {
    let mut call = azure_create();
    call.api_version = Some(String::new());
    let request = request_of(WireCall::AzureCreate(&call));
    assert_eq!(
        request.query,
        vec![("api-version".to_owned(), "2025-02-01-preview".to_owned())]
    );
}

#[test]
fn request_list_sends_the_cursor_and_a_zero_limit() {
    let key = SecretString::from("sk-test");
    let timeout = openai_timeout();
    let call = OpenAiReadCall {
        values: ReadValues {
            is_async: false,
            operation: ReadOperation::List {
                after: Some("cursor"),
                limit: Some(0),
            },
            timeout: &timeout,
            max_retries: None,
        },
        api_base: "http://127.0.0.1:9/v1".to_owned(),
        api_key: Some(&key),
        api_version: None,
        organization: None,
    };
    let request = request_of(WireCall::OpenAiRead(&call));
    assert_eq!(request.method, Method::GET);
    assert_eq!(
        request.url.as_str(),
        "http://127.0.0.1:9/v1/fine_tuning/jobs"
    );
    assert_eq!(
        header(&request.headers, "accept").as_deref(),
        Some("application/json")
    );
    assert_eq!(
        request.query,
        vec![
            ("after".to_owned(), "cursor".to_owned()),
            ("limit".to_owned(), "0".to_owned()),
        ]
    );
}

#[test]
fn request_list_drops_an_empty_cursor() {
    let key = SecretString::from("sk-test");
    let timeout = openai_timeout();
    let call = OpenAiReadCall {
        values: ReadValues {
            is_async: false,
            operation: ReadOperation::List {
                after: Some(""),
                limit: None,
            },
            timeout: &timeout,
            max_retries: None,
        },
        api_base: "http://127.0.0.1:9/v1".to_owned(),
        api_key: Some(&key),
        api_version: None,
        organization: None,
    };
    let request = request_of(WireCall::OpenAiRead(&call));
    assert!(request.query.is_empty());
}

#[test]
fn request_retrieve_appends_the_job_id() {
    let key = SecretString::from("sk-test");
    let timeout = openai_timeout();
    let call = OpenAiReadCall {
        values: ReadValues {
            is_async: true,
            operation: ReadOperation::Retrieve { job_id: "ftjob-1" },
            timeout: &timeout,
            max_retries: None,
        },
        api_base: "http://127.0.0.1:9/v1".to_owned(),
        api_key: Some(&key),
        api_version: None,
        organization: Some("org-1"),
    };
    let request = request_of(WireCall::OpenAiRead(&call));
    assert_eq!(
        request.url.as_str(),
        "http://127.0.0.1:9/v1/fine_tuning/jobs/ftjob-1"
    );
    assert!(request.query.is_empty());
    assert_eq!(
        header(&request.headers, "openai-organization").as_deref(),
        Some("org-1")
    );
    assert_eq!(
        header(&request.headers, "accept").as_deref(),
        Some("application/json")
    );
}

#[derive(Clone, Copy)]
enum Route {
    Retrieve,
    Cancel,
}

#[rstest]
#[case::retrieve_plain(Route::Retrieve, "ftjob-1", Some("ftjob-1"))]
#[case::retrieve_slash(Route::Retrieve, "a/b", Some("a%2Fb"))]
#[case::retrieve_question(Route::Retrieve, "a?b=c", Some("a%3Fb%3Dc"))]
#[case::retrieve_empty(Route::Retrieve, "", None)]
#[case::retrieve_dot(Route::Retrieve, ".", None)]
#[case::retrieve_dot_dot(Route::Retrieve, "..", None)]
#[case::cancel_plain(Route::Cancel, "ftjob-1", Some("ftjob-1/cancel"))]
#[case::cancel_slash(Route::Cancel, "a/b", Some("a%2Fb/cancel"))]
#[case::cancel_question(Route::Cancel, "a?b=c", Some("a%3Fb%3Dc/cancel"))]
#[case::cancel_empty(Route::Cancel, "", None)]
#[case::cancel_dot(Route::Cancel, ".", None)]
#[case::cancel_dot_dot(Route::Cancel, "..", None)]
fn request_quotes_the_job_id_as_one_path_segment(
    #[case] route: Route,
    #[case] job_id: &str,
    #[case] tail: Option<&str>,
) {
    let key = SecretString::from("sk-test");
    let timeout = openai_timeout();
    let read_call = OpenAiReadCall {
        values: ReadValues {
            is_async: false,
            operation: ReadOperation::Retrieve { job_id },
            timeout: &timeout,
            max_retries: None,
        },
        api_base: "http://127.0.0.1:9/v1".to_owned(),
        api_key: Some(&key),
        api_version: None,
        organization: None,
    };
    let cancel_call = OpenAiFineTuningCancel {
        values: FineTuningCancelValues {
            is_async: false,
            job_id,
            timeout: &timeout,
            max_retries: None,
        },
        api_base: "http://127.0.0.1:9/v1".to_owned(),
        api_key: Some(&key),
        api_version: None,
        organization: None,
        client: None,
    };
    let call = match route {
        Route::Retrieve => WireCall::OpenAiRead(&read_call),
        Route::Cancel => WireCall::OpenAiCancel(&cancel_call),
    };
    let Some(suffix) = tail else {
        let error = request_for(call, None).expect_err("the id cannot be one path segment");
        assert!(matches!(error, FineTuningDispatchError::JobId(_)));
        return;
    };
    let request = request_of(call);
    let expected = format!("http://127.0.0.1:9/v1/fine_tuning/jobs/{suffix}");
    assert_eq!(request.url.as_str(), expected.as_str());
    assert!(request.query.is_empty());
}

#[test]
fn request_azure_list_names_the_api_version() {
    let key = SecretString::from("sk-azure");
    let timeout = openai_timeout();
    let call = AzureReadCall {
        values: ReadValues {
            is_async: false,
            operation: ReadOperation::List {
                after: None,
                limit: Some(5),
            },
            timeout: &timeout,
            max_retries: None,
        },
        api_base: Some("https://example.openai.azure.com"),
        api_key: Some(&key),
        api_version: None,
        organization: Some("org-1"),
    };
    let request = request_of(WireCall::AzureRead(&call));
    assert_eq!(
        request.url.as_str(),
        "https://example.openai.azure.com/openai/fine_tuning/jobs"
    );
    assert_eq!(
        request.query,
        vec![
            ("api-version".to_owned(), "2025-02-01-preview".to_owned()),
            ("limit".to_owned(), "5".to_owned()),
        ]
    );
    assert_eq!(
        header(&request.headers, "api-key").as_deref(),
        Some("sk-azure")
    );
    assert_eq!(
        header(&request.headers, "accept").as_deref(),
        Some("application/json")
    );
}

#[test]
fn request_azure_retrieve_quotes_the_job_id() {
    let key = SecretString::from("sk-azure");
    let timeout = openai_timeout();
    let call = AzureReadCall {
        values: ReadValues {
            is_async: false,
            operation: ReadOperation::Retrieve { job_id: "a/b" },
            timeout: &timeout,
            max_retries: None,
        },
        api_base: Some("https://example.openai.azure.com"),
        api_key: Some(&key),
        api_version: Some("2024-10-01"),
        organization: None,
    };
    let request = request_of(WireCall::AzureRead(&call));
    assert_eq!(request.method, Method::GET);
    assert_eq!(
        request.url.as_str(),
        "https://example.openai.azure.com/openai/fine_tuning/jobs/a%2Fb"
    );
    assert_eq!(
        request.query,
        vec![("api-version".to_owned(), "2024-10-01".to_owned())]
    );
}

#[test]
fn request_cancel_posts_without_a_body() {
    let key = SecretString::from("sk-test");
    let timeout = openai_timeout();
    let call = OpenAiFineTuningCancel {
        values: FineTuningCancelValues {
            is_async: false,
            job_id: "ftjob-1",
            timeout: &timeout,
            max_retries: None,
        },
        api_base: "http://127.0.0.1:9/v1".to_owned(),
        api_key: Some(&key),
        api_version: None,
        organization: Some("org-1"),
        client: None,
    };
    let request = request_of(WireCall::OpenAiCancel(&call));
    assert_eq!(request.method, Method::POST);
    assert_eq!(
        request.url.as_str(),
        "http://127.0.0.1:9/v1/fine_tuning/jobs/ftjob-1/cancel"
    );
    assert!(request.query.is_empty());
    assert!(matches!(request.body, RequestBody::Empty));
    assert_eq!(
        header(&request.headers, "authorization").as_deref(),
        Some("Bearer sk-test")
    );
    assert_eq!(
        header(&request.headers, "accept").as_deref(),
        Some("application/json")
    );
}

#[test]
fn request_azure_cancel_quotes_the_job_id() {
    let key = SecretString::from("sk-azure");
    let timeout = openai_timeout();
    let call = AzureFineTuningCancel {
        values: FineTuningCancelValues {
            is_async: false,
            job_id: "a/b",
            timeout: &timeout,
            max_retries: None,
        },
        api_base: Some("https://example.openai.azure.com"),
        api_key: Some(&key),
        api_version: None,
        organization: None,
    };
    let request = request_of(WireCall::AzureCancel(&call));
    assert_eq!(
        request.url.as_str(),
        "https://example.openai.azure.com/openai/fine_tuning/jobs/a%2Fb/cancel"
    );
}

#[test]
fn request_cancel_keeps_the_structured_read_timeout() {
    let key = SecretString::from("sk-azure");
    let timeout = FineTuningTimeout::Structured(StructuredTimeout {
        connect: Some(5.0_f64),
        read: Some(15.0_f64),
        write: Some(25.0_f64),
        pool: None,
    });
    let call = AzureFineTuningCancel {
        values: FineTuningCancelValues {
            is_async: true,
            job_id: "ftjob-1",
            timeout: &timeout,
            max_retries: None,
        },
        api_base: Some("https://example.openai.azure.com"),
        api_key: Some(&key),
        api_version: Some("2025-02-01-preview"),
        organization: None,
    };
    let request = request_of(WireCall::AzureCancel(&call));
    assert_eq!(request.deadline, Duration::from_secs(15));
    assert_eq!(
        request.query,
        vec![("api-version".to_owned(), "2025-02-01-preview".to_owned())]
    );
}

#[test]
fn request_a_zero_timeout_falls_back_to_ten_minutes() {
    assert_eq!(
        deadline(&FineTuningTimeout::Seconds(0.0)),
        Duration::from_secs(600)
    );
    let only_connect = FineTuningTimeout::Structured(StructuredTimeout {
        connect: Some(5.0_f64),
        read: None,
        write: None,
        pool: None,
    });
    assert_eq!(deadline(&only_connect), Duration::from_secs(5));
}

#[test]
fn request_structured_timeout_falls_back_through_write_then_pool() {
    let only_write = FineTuningTimeout::Structured(StructuredTimeout {
        connect: None,
        read: None,
        write: Some(25.0_f64),
        pool: Some(7.0_f64),
    });
    assert_eq!(deadline(&only_write), Duration::from_secs(25));
    let only_pool = FineTuningTimeout::Structured(StructuredTimeout {
        connect: None,
        read: None,
        write: None,
        pool: Some(7.0_f64),
    });
    assert_eq!(deadline(&only_pool), Duration::from_secs(7));
}

#[test]
fn request_an_invalid_api_base_is_a_url_error() {
    let mut call = openai_create();
    call.api_base = "::".to_owned();
    let error =
        request_for(WireCall::OpenAiCreate(&call), None).expect_err("the api_base is not a url");
    assert!(matches!(error, FineTuningDispatchError::Url { .. }));
}

#[test]
fn request_an_invalid_header_value_is_a_header_error() {
    let mut call = openai_create();
    call.organization = Some("bad\norg".to_owned());
    let error = request_for(WireCall::OpenAiCreate(&call), None)
        .expect_err("a newline cannot be a header value");
    let FineTuningDispatchError::Header { name, .. } = error else {
        panic!("the header is the invalid part");
    };
    assert_eq!(name, "openai-organization");
}

#[test]
fn request_create_route_returns_the_azure_flag() {
    let openai = openai_create();
    assert!(!flag_of(WireCall::OpenAiCreate(&openai)));
    assert_eq!(
        request_of(WireCall::OpenAiCreate(&openai)).method,
        Method::POST
    );
    let azure = azure_create();
    assert!(flag_of(WireCall::AzureCreate(&azure)));
    let request = request_of(WireCall::AzureCreate(&azure));
    assert_eq!(
        header(&request.headers, "api-key").as_deref(),
        Some("sk-azure")
    );
}

#[test]
fn request_read_route_names_the_azure_flag() {
    let key = SecretString::from("sk-test");
    let timeout = openai_timeout();
    let openai = OpenAiReadCall {
        values: ReadValues {
            is_async: false,
            operation: ReadOperation::List {
                after: None,
                limit: None,
            },
            timeout: &timeout,
            max_retries: None,
        },
        api_base: "http://127.0.0.1:9/v1".to_owned(),
        api_key: Some(&key),
        api_version: None,
        organization: None,
    };
    assert!(!flag_of(WireCall::OpenAiRead(&openai)));
    let azure = AzureReadCall {
        values: ReadValues {
            is_async: false,
            operation: ReadOperation::List {
                after: None,
                limit: None,
            },
            timeout: &timeout,
            max_retries: None,
        },
        api_base: Some("https://example.openai.azure.com"),
        api_key: Some(&key),
        api_version: None,
        organization: None,
    };
    let request = request_of(WireCall::AzureRead(&azure));
    assert!(flag_of(WireCall::AzureRead(&azure)));
    assert_eq!(request.method, Method::GET);
}

#[test]
fn request_cancel_route_builds_the_azure_url() {
    let key = SecretString::from("sk-azure");
    let timeout = openai_timeout();
    let azure = AzureFineTuningCancel {
        values: FineTuningCancelValues {
            is_async: false,
            job_id: "ftjob-1",
            timeout: &timeout,
            max_retries: None,
        },
        api_base: Some("https://example.openai.azure.com"),
        api_key: Some(&key),
        api_version: None,
        organization: None,
    };
    let request = request_of(WireCall::AzureCancel(&azure));
    assert!(flag_of(WireCall::AzureCancel(&azure)));
    assert_eq!(
        request.url.as_str(),
        "https://example.openai.azure.com/openai/fine_tuning/jobs/ftjob-1/cancel"
    );
}

#[test]
fn request_response_headers_keep_the_text_values() {
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-request-id"),
        HeaderValue::from_static("abc"),
    );
    headers.insert(
        HeaderName::from_static("retry-after"),
        HeaderValue::from_static("1"),
    );
    let kept = response_headers(&headers);
    assert_eq!(kept.get("x-request-id").map(String::as_str), Some("abc"));
    assert_eq!(kept.get("retry-after").map(String::as_str), Some("1"));
}

#[test]
fn request_response_headers_decode_latin1() {
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("x-request-id"),
        HeaderValue::from_static("abc"),
    );
    headers.insert(
        HeaderName::from_static("x-binary"),
        HeaderValue::from_bytes(b"bad\xff").expect("the value is a header value"),
    );
    let kept = response_headers(&headers);
    assert_eq!(kept.get("x-request-id").map(String::as_str), Some("abc"));
    assert_eq!(kept.get("x-binary").map(String::as_str), Some("bad\u{ff}"));
}

#[test]
fn error_missing_openai_key() {
    let mut call = openai_create();
    call.api_key = None;
    let error =
        request_for(WireCall::OpenAiCreate(&call), None).expect_err("no key means no request");
    assert!(matches!(error, FineTuningDispatchError::MissingOpenAiKey));
}

#[test]
fn error_missing_azure_base() {
    let mut call = azure_create();
    call.api_base = None;
    let error =
        request_for(WireCall::AzureCreate(&call), None).expect_err("no base means no request");
    assert!(matches!(error, FineTuningDispatchError::MissingAzureBase));
}

#[test]
fn error_missing_azure_key() {
    let mut call = azure_create();
    call.api_key = None;
    let error =
        request_for(WireCall::AzureCreate(&call), None).expect_err("no key means no request");
    assert!(matches!(error, FineTuningDispatchError::MissingAzureKey));
}

#[test]
fn error_a_read_call_needs_its_key() {
    let timeout = openai_timeout();
    let call = OpenAiReadCall {
        values: ReadValues {
            is_async: false,
            operation: ReadOperation::List {
                after: None,
                limit: None,
            },
            timeout: &timeout,
            max_retries: None,
        },
        api_base: "http://127.0.0.1:9/v1".to_owned(),
        api_key: None,
        api_version: None,
        organization: None,
    };
    let error =
        request_for(WireCall::OpenAiRead(&call), None).expect_err("no key means no request");
    assert!(matches!(error, FineTuningDispatchError::MissingOpenAiKey));
}

#[test]
fn error_provider_error_keeps_status_body_and_headers() {
    let body = serde_json::from_str::<Json>(
        r#"{"error":{"message":"slow down","type":"rate_limit","param":null,"code":"429"}}"#,
    )
    .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        HeaderName::from_static("retry-after"),
        HeaderValue::from_static("1"),
    );
    let response = UpstreamResponse {
        status: 429,
        headers,
        body: serde_json::to_vec(&body).expect("the body serializes"),
    };
    let FineTuningDispatchError::Provider {
        origin: ResponseOrigin::Sdk,
        status,
        body: kept_body,
        headers: kept_headers,
        ..
    } = provider_error(&response, ResponseOrigin::Sdk, WireResponse::default())
    else {
        panic!("the provider error carries the answer");
    };
    assert_eq!(status, 429);
    assert_eq!(kept_body, body);
    assert_eq!(
        error_message(&kept_body),
        "slow down".to_owned(),
        "the error message is read from the provider body"
    );
    assert_eq!(
        kept_headers.get("retry-after").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        provider_error(&response, ResponseOrigin::Sdk, WireResponse::default()).to_string(),
        "the provider answered with status 429"
    );
}

#[test]
fn error_provider_error_keeps_a_text_body() {
    let response = UpstreamResponse {
        status: 500,
        headers: HeaderMap::new(),
        body: b"oops".to_vec(),
    };
    let FineTuningDispatchError::Provider { status, body, .. } =
        provider_error(&response, ResponseOrigin::Sdk, WireResponse::default())
    else {
        panic!("the provider error carries the answer");
    };
    assert_eq!(status, 500);
    assert_eq!(body, Json::Text("oops".to_owned()));
    assert_eq!(error_message(&body), "");
}

#[test]
fn error_provider_error_keeps_invalid_utf8_as_an_empty_text() {
    let response = UpstreamResponse {
        status: 502,
        headers: HeaderMap::new(),
        body: vec![0xff],
    };
    let FineTuningDispatchError::Provider { body, .. } =
        provider_error(&response, ResponseOrigin::Sdk, WireResponse::default())
    else {
        panic!("the provider error carries the answer");
    };
    assert_eq!(body, Json::Text(String::new()));
}

#[test]
fn error_message_reads_only_a_text_message() {
    let missing = serde_json::from_str::<Json>(r#"{"code":"429"}"#).unwrap();
    assert_eq!(error_message(&missing), "");
    let plain = serde_json::from_str::<Json>(r#"{"error":"slow down"}"#).unwrap();
    assert_eq!(error_message(&plain), "");
    let non_text = serde_json::from_str::<Json>(r#"{"error":{"message":42}}"#).unwrap();
    assert_eq!(error_message(&non_text), "");
    let text = serde_json::from_str::<Json>(r#"{"error":{"message":"slow down"}}"#).unwrap();
    assert_eq!(error_message(&text), "slow down");
}
