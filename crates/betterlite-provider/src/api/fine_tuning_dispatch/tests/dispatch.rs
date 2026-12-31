#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::fine_tuning_cancel_call::{
    AzureFineTuningCancel, FineTuningCancelDispatch as _, FineTuningCancelTarget,
    FineTuningCancelValues, OpenAiFineTuningCancel,
};
use betterlite_core::api::fine_tuning_create::{
    FineTuningCreateDispatch as _, FineTuningCreateTarget,
};
use betterlite_core::api::fine_tuning_read::{
    AzureReadCall, FineTuningReadDispatch as _, OpenAiReadCall, ReadOperation, ReadTarget,
    ReadValues,
};
use betterlite_http::proxy::ProxiedClient;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::{Serving, serve};
use betterlite_models::decisions::Json;
use betterlite_openai::fine_tuning::job::JobStatus;
use betterlite_test_ports::refused_port::RefusedPort;
use secrecy::SecretString;

use super::vertex::tuning;
use super::{azure_create, openai_create, openai_timeout};
use crate::api::fine_tuning_dispatch::error::{FineTuningDispatchError, ResponseOrigin};
use crate::api::fine_tuning_dispatch::send::{CreateDispatch, WireDispatch};

const JOB: &str = r#"{"id":"ft_a","object":"fine_tuning.job","created_at":1720000000,"model":"gpt-4o-mini","status":"queued","training_file":"file_train","organization_id":"org_a","result_files":[],"seed":3,"hyperparameters":{"n_epochs":3}}"#;
const AZURE_JOB: &str = r#"{"id":"ft_az","object":"fine_tuning.job","created_at":1720000100,"model":"gpt-4o-mini","status":"pending","training_file":"file_train","hyperparameters":{"n_epochs":2}}"#;
const ERROR_BODY: &str =
    r#"{"error":{"message":"slow down","type":"rate_limit","param":null,"code":"429"}}"#;

pub(super) fn client() -> ProxiedClient {
    let environment: BTreeMap<String, String> = BTreeMap::new();
    let policy =
        ProxyPolicy::resolve(&ProxyTrust::default(), &environment).expect("the proxy resolves");
    ProxiedClient::outbound(&Arc::new(policy)).expect("the outbound client builds")
}

pub(super) fn request_header<'request>(
    request: &'request Request,
    name: &str,
) -> Option<&'request str> {
    request.head.lines().skip(1).find_map(|line| {
        let (found, value) = line.split_once(':')?;
        found.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

fn serve_job(status: &str, body: &str) -> Serving {
    serve(
        reply(status, &[("content-type", "application/json")], body),
        Duration::ZERO,
    )
    .expect("the fixture server starts")
}

#[tokio::test]
async fn dispatch_create_posts_the_built_request_and_answers_the_job() {
    let serving = serve_job("200 OK", JOB);
    let mut call = openai_create();
    call.api_base = format!("http://{}/v1/", serving.address);
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let job = dispatch
        .create(FineTuningCreateTarget::OpenAi(call))
        .await
        .expect("the create answers the job");
    assert_eq!(job.id, "ft_a");
    assert_eq!(job.organization_id, "org_a");
    let request = serving.finish().expect("the server saw the request");
    assert_eq!(request.line, "POST /v1/fine_tuning/jobs HTTP/1.1");
    assert_eq!(
        request_header(&request, "authorization"),
        Some("Bearer sk-test")
    );
    assert_eq!(
        request_header(&request, "content-type"),
        Some("application/json")
    );
    assert!(request.body.contains(r#""model":"gpt-4o-mini""#));
}

#[tokio::test]
async fn dispatch_create_sends_the_integrations_list() {
    let serving = serve_job("200 OK", JOB);
    let mut call = openai_create();
    call.api_base = format!("http://{}/v1", serving.address);
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: Some(vec![Json::Text("wandb".to_owned())]),
    };
    dispatch
        .create(FineTuningCreateTarget::OpenAi(call))
        .await
        .expect("the create answers the job");
    let request = serving.finish().expect("the server saw the request");
    let Json::Object(fields) =
        serde_json::from_str::<Json>(&request.body).expect("the request body is JSON")
    else {
        panic!("the request body is an object");
    };
    assert_eq!(
        fields.get("integrations"),
        Some(&Json::List(vec![Json::Text("wandb".to_owned())]))
    );
}

#[tokio::test]
async fn dispatch_create_answers_the_azure_job() {
    let serving = serve_job("200 OK", AZURE_JOB);
    let mut call = azure_create();
    call.api_base = Some(format!("http://{}", serving.address));
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let job = dispatch
        .create(FineTuningCreateTarget::Azure(call))
        .await
        .expect("the azure create answers the job");
    assert_eq!(job.id, "ft_az");
    assert_eq!(job.status, JobStatus::Queued);
    assert_eq!(job.organization_id, "");
    assert!(job.result_files.is_empty());
    let request = serving.finish().expect("the server saw the request");
    assert_eq!(
        request.line,
        "POST /openai/fine_tuning/jobs?api-version=2025-02-01-preview HTTP/1.1"
    );
    assert_eq!(request_header(&request, "api-key"), Some("sk-azure"));
}

#[tokio::test]
async fn dispatch_create_answers_the_provider_error() {
    let reply_headers = [("content-type", "application/json"), ("retry-after", "1")];
    let serving = serve(
        reply("429 Too Many Requests", &reply_headers, ERROR_BODY),
        Duration::ZERO,
    )
    .expect("the fixture server starts");
    let mut call = openai_create();
    call.api_base = format!("http://{}/v1", serving.address);
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let error = dispatch
        .create(FineTuningCreateTarget::OpenAi(call))
        .await
        .expect_err("the provider refused the create");
    let FineTuningDispatchError::Provider {
        origin: ResponseOrigin::Sdk,
        status: 429,
        body,
        headers,
        ..
    } = error
    else {
        panic!("the provider answer is a provider error");
    };
    assert_eq!(headers.get("retry-after").map(String::as_str), Some("1"));
    let Json::Object(fields) = body else {
        panic!("the provider body is an object");
    };
    let Some(Json::Object(detail)) = fields.get("error") else {
        panic!("the provider body names the error");
    };
    assert_eq!(
        detail.get("message"),
        Some(&Json::Text("slow down".to_owned()))
    );
}

#[tokio::test]
async fn dispatch_create_treats_a_non_success_status_as_a_provider_error() {
    let serving = serve_job("300 Multiple Choices", ERROR_BODY);
    let mut call = openai_create();
    call.api_base = format!("http://{}/v1", serving.address);
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let error = dispatch
        .create(FineTuningCreateTarget::OpenAi(call))
        .await
        .expect_err("only a 2xx answer is accepted");
    assert!(matches!(
        error,
        FineTuningDispatchError::Provider { status: 300, .. }
    ));
    let _request = serving.finish().expect("the server saw the request");
}

#[tokio::test]
async fn dispatch_create_answers_a_decode_failure() {
    let serving = serve_job("200 OK", "{}");
    let mut call = openai_create();
    call.api_base = format!("http://{}/v1", serving.address);
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let error = dispatch
        .create(FineTuningCreateTarget::OpenAi(call))
        .await
        .expect_err("the empty job cannot decode");
    assert!(matches!(error, FineTuningDispatchError::Decode { .. }));
    let _request = serving.finish().expect("the server saw the request");
}

#[tokio::test]
async fn dispatch_create_answers_a_transport_failure() {
    let refused = RefusedPort::bind().expect("a closed port");
    let mut call = openai_create();
    call.api_base = format!("http://{}/v1", refused.address);
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let error = dispatch
        .create(FineTuningCreateTarget::OpenAi(call))
        .await
        .expect_err("the connection is refused");
    assert!(matches!(error, FineTuningDispatchError::Transport { .. }));
}

#[tokio::test]
async fn dispatch_create_answers_a_buffered_transport_failure() {
    let partial = b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\nconnection: close\r\n\r\n{}".to_vec();
    let serving = serve(partial, Duration::ZERO).expect("the fixture server starts");
    let mut call = openai_create();
    call.api_base = format!("http://{}/v1", serving.address);
    let dispatch = CreateDispatch {
        inner: WireDispatch { client: client() },
        vertex: tuning(None),
        integrations: None,
    };
    let error = dispatch
        .create(FineTuningCreateTarget::OpenAi(call))
        .await
        .expect_err("the reply stops before its content length");
    assert!(matches!(error, FineTuningDispatchError::Transport { .. }));
    let _request = serving.finish().expect("the server saw the request");
}

#[tokio::test]
async fn dispatch_read_answers_the_provider_body() {
    let serving = serve_job("200 OK", JOB);
    let timeout = openai_timeout();
    let key = SecretString::from("sk-test");
    let call = OpenAiReadCall {
        values: ReadValues {
            is_async: false,
            operation: ReadOperation::List {
                after: Some("cursor"),
                limit: Some(2),
            },
            timeout: &timeout,
            max_retries: None,
        },
        api_base: format!("http://{}/v1", serving.address),
        api_key: Some(&key),
        api_version: None,
        organization: None,
    };
    let dispatch = WireDispatch { client: client() };
    let body = dispatch
        .read(ReadTarget::OpenAi(call))
        .await
        .expect("the read answers the page");
    assert_eq!(body.as_slice(), JOB.as_bytes());
    let request = serving.finish().expect("the server saw the request");
    assert_eq!(
        request.line,
        "GET /v1/fine_tuning/jobs?after=cursor&limit=2 HTTP/1.1"
    );
    assert_eq!(request_header(&request, "accept"), Some("application/json"));
}

#[tokio::test]
async fn dispatch_azure_read_names_the_api_version() {
    let serving = serve_job("200 OK", JOB);
    let timeout = openai_timeout();
    let key = SecretString::from("sk-azure");
    let base = format!("http://{}", serving.address);
    let call = AzureReadCall {
        values: ReadValues {
            is_async: false,
            operation: ReadOperation::List {
                after: None,
                limit: None,
            },
            timeout: &timeout,
            max_retries: None,
        },
        api_base: Some(base.as_str()),
        api_key: Some(&key),
        api_version: None,
        organization: None,
    };
    let dispatch = WireDispatch { client: client() };
    let body = dispatch
        .read(ReadTarget::Azure(call))
        .await
        .expect("the read answers the page");
    assert_eq!(body.as_slice(), JOB.as_bytes());
    let request = serving.finish().expect("the server saw the request");
    assert_eq!(
        request.line,
        "GET /openai/fine_tuning/jobs?api-version=2025-02-01-preview HTTP/1.1"
    );
}

#[tokio::test]
async fn dispatch_cancel_posts_and_answers_the_job() {
    let serving = serve_job("200 OK", JOB);
    let timeout = openai_timeout();
    let key = SecretString::from("sk-test");
    let call = OpenAiFineTuningCancel {
        values: FineTuningCancelValues {
            is_async: false,
            job_id: "ftjob-1",
            timeout: &timeout,
            max_retries: None,
        },
        api_base: format!("http://{}/v1", serving.address),
        api_key: Some(&key),
        api_version: None,
        organization: None,
        client: None,
    };
    let dispatch = WireDispatch { client: client() };
    let job = dispatch
        .cancel(FineTuningCancelTarget::OpenAi(call))
        .await
        .expect("the cancel answers the job");
    assert_eq!(job.id, "ft_a");
    let request = serving.finish().expect("the server saw the request");
    assert_eq!(
        request.line,
        "POST /v1/fine_tuning/jobs/ftjob-1/cancel HTTP/1.1"
    );
    assert_eq!(request.body, "");
}

#[tokio::test]
async fn dispatch_cancel_answers_the_azure_job() {
    let serving = serve_job("200 OK", AZURE_JOB);
    let timeout = openai_timeout();
    let key = SecretString::from("sk-azure");
    let base = format!("http://{}", serving.address);
    let call = AzureFineTuningCancel {
        values: FineTuningCancelValues {
            is_async: false,
            job_id: "ftjob-1",
            timeout: &timeout,
            max_retries: None,
        },
        api_base: Some(base.as_str()),
        api_key: Some(&key),
        api_version: None,
        organization: None,
    };
    let dispatch = WireDispatch { client: client() };
    let job = dispatch
        .cancel(FineTuningCancelTarget::Azure(call))
        .await
        .expect("the azure cancel answers the job");
    assert_eq!(job.id, "ft_az");
    assert_eq!(job.status, JobStatus::Queued);
    assert_eq!(job.organization_id, "");
    let request = serving.finish().expect("the server saw the request");
    assert_eq!(
        request.line,
        "POST /openai/fine_tuning/jobs/ftjob-1/cancel?api-version=2025-02-01-preview HTTP/1.1"
    );
}

#[tokio::test]
async fn dispatch_failed_list_preserves_the_outbound_method_and_paging() {
    let serving = serve_job("429 Too Many Requests", ERROR_BODY);
    let timeout = openai_timeout();
    let key = SecretString::from("sk-test");
    let call = OpenAiReadCall {
        values: ReadValues {
            is_async: true,
            operation: ReadOperation::List {
                after: Some("last job"),
                limit: Some(3),
            },
            timeout: &timeout,
            max_retries: None,
        },
        api_base: format!("http://{}/v1", serving.address),
        api_key: Some(&key),
        api_version: None,
        organization: None,
    };
    let dispatch = WireDispatch { client: client() };
    let error = dispatch.read(ReadTarget::OpenAi(call)).await.unwrap_err();
    let FineTuningDispatchError::Provider { wire, .. } = error else {
        panic!("the list failed without a provider response");
    };
    let path = "/v1/fine_tuning/jobs?after=last+job&limit=3";
    assert_eq!(wire.url, format!("http://{}{path}", serving.address));
    assert_eq!(wire.method, "GET");
    assert_eq!(
        serving.finish().unwrap().line,
        format!("GET {path} HTTP/1.1")
    );
}
