#![cfg(test)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_openai::api::batch_records::CreateBatchRequest;
use betterlite_openai::batches::records::{BatchObject, BatchStatus};
use betterlite_vertex::provider_metadata::timestamp::LocalTimeContext;
use betterlite_vertex::token_cache::CredentialCache;
use betterlite_vertex::vertex_batch_create::error::VertexBatchCreateError;
use betterlite_vertex::vertex_batch_lifecycle::error::VertexBatchLifecycleError;
use betterlite_vertex::vertex_batch_records::response::BatchList;
use betterlite_vertex::vertex_batch_records::types::VertexAIBatchPredictionJob;
use http::Method;
use jiff::tz::TimeZone;
use secrecy::SecretString;
use uuid::Uuid;

use super::batches::run_batch;
use super::{BatchOperation, Services, VertexServicePrepared, VertexServiceResult};
use support::{Scripted, TokenPerCredential, cache};

const HOST_A: &str =
    "https://us-central1-aiplatform.googleapis.com/v1/projects/proj-a/locations/us-central1";
const HOST_B: &str =
    "https://us-central1-aiplatform.googleapis.com/v1/projects/proj-b/locations/us-central1";
const TUNED: &str = "gs://bucket/endpoints/222/file.jsonl";
const DEPLOYED: &str =
    r#"{"deployedModels":[{"model":"projects/proj-a/locations/us-central1/models/9"}]}"#;
const JOB: &str = r#"{"name":"projects/proj-a/locations/us-central1/batchPredictionJobs/777","state":"JOB_STATE_PENDING","createTime":"2024-01-01T00:00:00.000000Z","inputConfig":{"gcsSource":{"uris":["gs://bucket/file.jsonl"]}}}"#;
const CANCELLING: &str = r#"{"name":"projects/proj-a/locations/us-central1/batchPredictionJobs/777","state":"JOB_STATE_CANCELLING","createTime":"2024-01-01T00:00:00.000000Z","inputConfig":{"gcsSource":{"uris":["gs://bucket/file.jsonl"]}}}"#;
const PAGE: &str = r#"{"batchPredictionJobs":[{"name":"projects/proj-a/locations/us-central1/batchPredictionJobs/777","state":"JOB_STATE_RUNNING","createTime":"2024-01-01T00:00:00.000000Z"}],"nextPageToken":"page-3"}"#;
const UTC: LocalTimeContext = LocalTimeContext {
    zone: TimeZone::UTC,
};

fn deployment(credential: &str, project: &str) -> VertexServicePrepared {
    VertexServicePrepared {
        credentials: Some(Arc::new(ConfiguredCredentials::Text(SecretString::from(
            credential.to_owned(),
        )))),
        project: Some(project.to_owned()),
        location: Some("us-central1".to_owned()),
        api_base: None,
        custom_endpoint: false,
    }
}

fn create(input: &str) -> CreateBatchRequest {
    CreateBatchRequest {
        completion_window: None,
        endpoint: None,
        input_file_id: Some(input.to_owned()),
        metadata: None,
        output_expires_after: None,
        extra_headers: None,
        extra_body: None,
        timeout: None,
    }
}

fn services<'call>(
    transport: &'call Scripted,
    credentials: &'call CredentialCache,
) -> Services<'call, Scripted, Scripted> {
    Services {
        transport,
        fetcher: transport,
        credentials,
        local: &UTC,
    }
}

fn batch(result: VertexServiceResult) -> BatchObject {
    let VertexServiceResult::Batch(object) = result else {
        panic!("a single batch was expected");
    };
    *object
}

fn page(result: VertexServiceResult) -> BatchList {
    let VertexServiceResult::Batches(list) = result else {
        panic!("a batch page was expected");
    };
    *list
}

#[tokio::test]
async fn batch_create_resolves_the_tuned_endpoint_before_the_post() {
    let transport = Scripted::new(&[(200, DEPLOYED), (200, JOB)]);
    let executor = Arc::new(TokenPerCredential::default());
    let credentials = cache(&executor);
    let input = create(TUNED);
    let operation = BatchOperation::Create {
        request: &input,
        display_id: Uuid::nil(),
    };
    let result = run_batch(
        &deployment("cred-a", "proj-a"),
        operation,
        Some(Duration::from_secs(5)),
        &services(&transport, &credentials),
    )
    .await
    .unwrap();
    assert_eq!(batch(result).id, "777");
    let seen = transport.seen();
    let calls: Vec<(Method, String, bool)> = seen
        .iter()
        .map(|call| (call.method.clone(), call.url.clone(), call.protected))
        .collect();
    assert_eq!(
        calls,
        vec![
            (Method::GET, format!("{HOST_A}/endpoints/222"), true),
            (Method::POST, format!("{HOST_A}/batchPredictionJobs"), false),
        ]
    );
    let posted: VertexAIBatchPredictionJob = serde_json::from_slice(&seen[1].body).unwrap();
    assert_eq!(
        posted.model,
        "projects/proj-a/locations/us-central1/models/9"
    );
    assert_eq!(seen[1].deadline, Duration::from_secs(600));
    assert_eq!(seen[1].authorization, "Bearer tok-cred-a");
    assert!(seen[1].sensitive);
}

#[tokio::test]
async fn batch_cancel_posts_with_the_timeout_then_reads_the_job_back() {
    let transport = Scripted::new(&[(200, "{}"), (200, CANCELLING)]);
    let executor = Arc::new(TokenPerCredential::default());
    let credentials = cache(&executor);
    let result = run_batch(
        &deployment("cred-a", "proj-a"),
        BatchOperation::Cancel { batch_id: "777" },
        Some(Duration::from_secs(5)),
        &services(&transport, &credentials),
    )
    .await
    .unwrap();
    assert_eq!(batch(result).status, BatchStatus::Cancelling);
    let seen = transport.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].method, Method::POST);
    assert_eq!(
        seen[0].url,
        format!("{HOST_A}/batchPredictionJobs/777:cancel")
    );
    assert_eq!(seen[0].body, b"{}".to_vec());
    assert_eq!(seen[0].deadline, Duration::from_secs(5));
    assert_eq!(seen[1].method, Method::GET);
    assert_eq!(seen[1].url, format!("{HOST_A}/batchPredictionJobs/777"));
    assert!(!seen[1].protected);
}

#[tokio::test]
async fn batch_retrieve_reads_through_the_protected_get() {
    let transport = Scripted::new(&[(200, JOB)]);
    let executor = Arc::new(TokenPerCredential::default());
    let credentials = cache(&executor);
    let result = run_batch(
        &deployment("cred-a", "proj-a"),
        BatchOperation::Retrieve { batch_id: "777" },
        None,
        &services(&transport, &credentials),
    )
    .await
    .unwrap();
    let object = batch(result);
    assert_eq!(object.id, "777");
    assert_eq!(object.status, BatchStatus::Validating);
    let seen = transport.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].protected);
    assert_eq!(seen[0].url, format!("{HOST_A}/batchPredictionJobs/777"));
}

#[tokio::test]
async fn batch_list_sends_one_page_request() {
    let transport = Scripted::new(&[(200, PAGE)]);
    let executor = Arc::new(TokenPerCredential::default());
    let credentials = cache(&executor);
    let operation = BatchOperation::List {
        after: Some("page-2"),
        limit: Some(25),
    };
    let result = run_batch(
        &deployment("cred-a", "proj-a"),
        operation,
        None,
        &services(&transport, &credentials),
    )
    .await
    .unwrap();
    let list = page(result);
    assert_eq!(list.data.len(), 1);
    assert!(list.has_more);
    assert_eq!(list.next_page_token.as_deref(), Some("page-3"));
    let seen = transport.seen();
    assert_eq!(seen.len(), 1);
    assert!(!seen[0].protected);
    assert_eq!(seen[0].url, format!("{HOST_A}/batchPredictionJobs"));
    assert_eq!(
        seen[0].query,
        vec![
            ("pageSize".to_owned(), "25".to_owned()),
            ("pageToken".to_owned(), "page-2".to_owned()),
        ]
    );
}

#[tokio::test]
async fn each_deployment_reads_with_its_own_credentials_and_project() {
    let transport = Scripted::new(&[(200, JOB), (200, JOB), (200, JOB)]);
    let executor = Arc::new(TokenPerCredential::default());
    let credentials = cache(&executor);
    let shared = services(&transport, &credentials);
    let first = deployment("cred-a", "proj-a");
    let second = deployment("cred-b", "proj-b");
    let read = BatchOperation::Retrieve { batch_id: "777" };
    run_batch(&first, read, None, &shared).await.unwrap();
    let read_second = BatchOperation::Retrieve { batch_id: "777" };
    run_batch(&second, read_second, None, &shared)
        .await
        .unwrap();
    let read_again = BatchOperation::Retrieve { batch_id: "777" };
    run_batch(&first, read_again, None, &shared).await.unwrap();
    assert_eq!(
        executor.loads(),
        vec![
            ("cred-a".to_owned(), Some("proj-a".to_owned())),
            ("cred-b".to_owned(), Some("proj-b".to_owned())),
        ]
    );
    let calls: Vec<(String, String)> = transport
        .seen()
        .into_iter()
        .map(|call| (call.url, call.authorization))
        .collect();
    let expected = [(HOST_A, "a"), (HOST_B, "b"), (HOST_A, "a")].map(|(host, name)| {
        (
            format!("{host}/batchPredictionJobs/777"),
            format!("Bearer tok-cred-{name}"),
        )
    });
    assert_eq!(calls, expected);
}

#[tokio::test]
async fn custom_endpoint_deployment_refuses_batch_create_before_the_token_lookup() {
    let transport = Scripted::new(&[]);
    let executor = Arc::new(TokenPerCredential::default());
    let credentials = cache(&executor);
    let custom = VertexServicePrepared {
        custom_endpoint: true,
        ..deployment("cred-a", "proj-a")
    };
    let input = create(TUNED);
    let operation = BatchOperation::Create {
        request: &input,
        display_id: Uuid::nil(),
    };
    let Err(error) = run_batch(
        &custom,
        operation,
        None,
        &services(&transport, &credentials),
    )
    .await
    else {
        panic!("a custom endpoint deployment has no batch surface");
    };
    assert!(matches!(
        error,
        VertexBatchLifecycleError::Batch(VertexBatchCreateError::CustomEndpoint)
    ));
    assert_eq!(error.status_code(), 400);
    assert!(executor.loads().is_empty());
    assert!(transport.seen().is_empty());
}

#[tokio::test]
async fn batch_retrieve_keeps_the_provider_status() {
    let transport = Scripted::new(&[(404, "no such job")]);
    let executor = Arc::new(TokenPerCredential::default());
    let credentials = cache(&executor);
    let Err(error) = run_batch(
        &deployment("cred-a", "proj-a"),
        BatchOperation::Retrieve { batch_id: "777" },
        None,
        &services(&transport, &credentials),
    )
    .await
    else {
        panic!("a 404 retrieve is an error");
    };
    assert!(matches!(
        error,
        VertexBatchLifecycleError::RetrieveStatus { status: 404, .. }
    ));
    assert_eq!(error.status_code(), 404);
}
