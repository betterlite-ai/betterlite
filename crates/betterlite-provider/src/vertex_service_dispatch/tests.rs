#![cfg(test)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use betterlite_config::sections::vertex_credential_sources::credential_source::ConfiguredCredentials;
use betterlite_models::controls::call_params::TrustedCredentials;
use betterlite_openai::api::batch_records::CreateBatchRequest;
use betterlite_openai::batches::records::{BatchObject, BatchStatus};
use betterlite_vertex::vertex_batch_create::error::VertexBatchCreateError;
use betterlite_vertex::vertex_batch_lifecycle::error::VertexBatchLifecycleError;
use betterlite_vertex::vertex_batch_records::response::BatchList;
use betterlite_vertex::vertex_batch_records::types::VertexAIBatchPredictionJob;
use http::Method;
use secrecy::{ExposeSecret as _, SecretString};
use uuid::Uuid;

use super::VertexServiceRequest;
use super::batches::run_batch;
use super::files::{Storage, file_deployment};
use super::native::ServiceOperation;
use super::{BatchOperation, VertexServicePrepared, VertexServiceResult};
use crate::operation::{OperationRequest, OperationResult};
use crate::prepared::PreparedRequest;
use support::Fixture;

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

fn deployment(credential: &str, project: &str) -> VertexServicePrepared {
    VertexServicePrepared {
        credentials: Some(Arc::new(ConfiguredCredentials::Text(SecretString::from(
            credential.to_owned(),
        )))),
        project: Some(project.to_owned()),
        location: Some("us-central1".to_owned()),
        api_base: None,
        custom_endpoint: false,
        storage: Storage::default(),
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
    let fixture = Fixture::new(&[(200, DEPLOYED), (200, JOB)]);
    let input = create(TUNED);
    let operation = BatchOperation::Create {
        request: &input,
        display_id: Uuid::nil(),
    };
    let result = run_batch(
        &deployment("cred-a", "proj-a"),
        operation,
        Some(Duration::from_secs(5)),
        &fixture.services(),
    )
    .await
    .unwrap();
    assert_eq!(batch(result).id, "777");
    let seen = fixture.transport.seen();
    assert_eq!(seen.len(), 2);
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
    let fixture = Fixture::new(&[(200, "{}"), (200, CANCELLING)]);
    let result = run_batch(
        &deployment("cred-a", "proj-a"),
        BatchOperation::Cancel { batch_id: "777" },
        Some(Duration::from_secs(5)),
        &fixture.services(),
    )
    .await
    .unwrap();
    assert_eq!(batch(result).status, BatchStatus::Cancelling);
    let seen = fixture.transport.seen();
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
    let fixture = Fixture::new(&[(200, JOB)]);
    let result = run_batch(
        &deployment("cred-a", "proj-a"),
        BatchOperation::Retrieve { batch_id: "777" },
        None,
        &fixture.services(),
    )
    .await
    .unwrap();
    let object = batch(result);
    assert_eq!(object.id, "777");
    assert_eq!(object.status, BatchStatus::Validating);
    let seen = fixture.transport.seen();
    assert_eq!(seen.len(), 1);
    assert!(seen[0].protected);
    assert_eq!(seen[0].url, format!("{HOST_A}/batchPredictionJobs/777"));
}

#[tokio::test]
async fn batch_list_sends_one_page_request() {
    let fixture = Fixture::new(&[(200, PAGE)]);
    let operation = BatchOperation::List {
        after: Some("page-2"),
        limit: Some(25),
    };
    let prepared = PreparedRequest::VertexService(deployment("cred-a", "proj-a"));
    let request = OperationRequest::VertexService(VertexServiceRequest);
    let response = fixture
        .services()
        .execute(
            &request,
            &prepared,
            ServiceOperation::Batch(operation, None),
        )
        .await
        .unwrap();
    let OperationResult::VertexService(result) = response else {
        panic!("expected a native batch result");
    };
    let list = page(result);
    assert_eq!(list.data.len(), 1);
    assert!(list.has_more);
    assert_eq!(list.next_page_token.as_deref(), Some("page-3"));
    let seen = fixture.transport.seen();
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
    let fixture = Fixture::new(&[(200, JOB), (200, JOB), (200, JOB)]);
    let shared = fixture.services();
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
        fixture.executor.loads(),
        vec![
            ("cred-a".to_owned(), Some("proj-a".to_owned())),
            ("cred-b".to_owned(), Some("proj-b".to_owned())),
        ]
    );
    let calls: Vec<(String, String)> = fixture
        .transport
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
    let fixture = Fixture::new(&[]);
    let custom = VertexServicePrepared {
        custom_endpoint: true,
        ..deployment("cred-a", "proj-a")
    };
    let input = create(TUNED);
    let operation = BatchOperation::Create {
        request: &input,
        display_id: Uuid::nil(),
    };
    let Err(error) = run_batch(&custom, operation, None, &fixture.services()).await else {
        panic!("a custom endpoint deployment has no batch surface");
    };
    assert!(matches!(
        error,
        VertexBatchLifecycleError::Batch(VertexBatchCreateError::CustomEndpoint)
    ));
    assert_eq!(error.status_code(), 400);
    assert!(fixture.executor.loads().is_empty());
    assert!(fixture.transport.seen().is_empty());
}

#[tokio::test]
async fn batch_retrieve_keeps_the_provider_status() {
    let fixture = Fixture::new(&[(404, "no such job")]);
    let Err(error) = run_batch(
        &deployment("cred-a", "proj-a"),
        BatchOperation::Retrieve { batch_id: "777" },
        None,
        &fixture.services(),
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

mod buffered;
mod capabilities;
mod files;
mod gateway;
mod retrieval;

#[test]
fn gateway_preserves_upstream_status_and_loads_one_account() {
    use super::native::NativeError;
    use crate::operation::OperationError;
    use betterlite_http::proxy::UpstreamResponse;
    use http::HeaderMap;

    let response = UpstreamResponse {
        status: 429,
        headers: HeaderMap::new(),
        body: Vec::new(),
    };
    let failed = NativeError::Operation(OperationError::Provider {
        response: Box::new(response),
    });
    assert_eq!(failed.status(), 429);
    assert_eq!(NativeError::Unsupported.status(), 500);
    let entry = VertexServicePrepared::resolved(
        Some("base".to_owned()),
        Some("a".to_owned()),
        Some("west".to_owned()),
        Some("account.json".to_owned()),
    )
    .unwrap();
    assert_eq!(entry.project.as_deref(), Some("a"));
    assert_eq!(
        entry.credentials.as_deref().unwrap().as_text(),
        Some("account.json")
    );
    assert_eq!(entry.api_base.as_deref(), Some("base"));
    assert_eq!(entry.location.as_deref(), Some("west"));
    assert!(!entry.custom_endpoint);
}

#[test]
fn registered_vertex_aliases_override_global_settings() {
    use betterlite_config::loader::ConfigLoader;
    use std::collections::BTreeMap;

    let fields = BTreeMap::from([
        ("vertex_ai_project", "docs-project"),
        ("vertex_ai_location", "us-east1"),
        ("vertex_ai_credentials", "docs-account.json"),
    ]);
    let config = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("litellm_settings: {vertex_project: common, vertex_location: us-central1}")
    .unwrap();
    let settings = &config.sections.vertex_credential_sources;
    let entry = VertexServicePrepared::configured(settings, None, &|key| {
        Ok(fields.get(key).map(|value| (*value).to_owned()))
    })
    .unwrap();
    assert_eq!(entry.project.as_deref(), Some("docs-project"));
    assert_eq!(entry.location.as_deref(), Some("us-east1"));
    assert_eq!(
        entry.credentials.unwrap().as_text(),
        Some("docs-account.json")
    );
}

#[test]
fn gateway_storage_uses_only_the_selected_snapshot_and_environment() {
    use betterlite_config::loader::ConfigLoader;
    use std::collections::BTreeMap;
    let defaults = ConfigLoader {
        lookup: BTreeMap::new(),
    }
    .load("litellm_settings: {vertex_project: common}")
    .unwrap();
    let env = BTreeMap::from([
        ("GCS_BUCKET_NAME".to_owned(), "global".to_owned()),
        (
            "VERTEXAI_CREDENTIALS".to_owned(),
            "fallback.json".to_owned(),
        ),
    ]);
    let fields = storage_credentials();
    let selected = file_deployment(&defaults, &env, Some(&fields), None).unwrap();
    assert_eq!(selected.project.as_deref(), Some("project"));
    assert_eq!(
        selected.credentials.unwrap().as_text(),
        Some("account.json")
    );
    assert_eq!(
        selected.storage.buckets.deployment.as_deref(),
        Some("local")
    );
    assert_eq!(
        selected.storage.buckets.deployment_alias.as_deref(),
        Some("alias")
    );
    assert_eq!(
        selected.storage.account.unwrap().expose_secret(),
        "account.json"
    );
    assert!(selected.custom_endpoint);
    assert!(selected.storage.trusted.allows_legacy());
    let other = file_deployment(&defaults, &env, None, None).unwrap();
    check_fallback(other);
}

fn storage_credentials() -> TrustedCredentials {
    TrustedCredentials {
        values: [
            ("vertex_project", "project"),
            ("vertex_credentials", "account.json"),
            ("bucket_name", "alias"),
            ("gcs_bucket_name", "local"),
            ("allow_legacy_cloud_file_ids", "true"),
            ("custom_endpoint", "true"),
        ]
        .map(|(key, value)| (key.to_owned(), SecretString::from(value)))
        .into_iter()
        .collect(),
    }
}

fn check_fallback(other: VertexServicePrepared) {
    assert_eq!(other.project.as_deref(), Some("common"));
    assert!(other.credentials.is_none());
    assert_eq!(other.storage.buckets.environment.as_deref(), Some("global"));
    assert!(other.storage.buckets.deployment.is_none());
    assert_eq!(
        other.storage.account.unwrap().expose_secret(),
        "fallback.json"
    );
    assert!(!other.custom_endpoint);
    assert!(!other.storage.trusted.allows_legacy());
}

#[test]
fn upload_thinking_uses_deployment_budgets_and_model_capabilities() {
    use super::files::thinking;
    use crate::vertex_dispatch::runtime::CatalogLookup;
    use betterlite_config::vertex::GeminiThinkingSettings;
    use betterlite_models::catalog::{ModelCatalog, UnknownFields};
    use betterlite_vertex::gemini_thinking::settings::MinimalEffortSupport as _;

    let catalog = ModelCatalog::parse(
        br#"{"off":{"supports_minimal_reasoning_effort":false},"on":{"supports_minimal_reasoning_effort":true}}"#,
        UnknownFields::Reject,
    ).unwrap();
    let lookup = CatalogLookup {
        catalog: Arc::new(catalog),
    };
    assert!(lookup.disables_minimal("off"));
    assert!(!lookup.disables_minimal("on"));
    assert!(!lookup.disables_minimal("absent"));
    let settings = GeminiThinkingSettings {
        budgets: [9, 17, 33, 65, 129, 257, 513, 0],
        default_thinking_level_low: true,
    };
    let actual = thinking(settings);
    let values = actual.budgets;
    assert_eq!(
        [
            values.minimal,
            values.minimal_flash,
            values.minimal_pro,
            values.minimal_flash_lite,
            values.low,
            values.medium,
            values.high,
            values.disable
        ],
        settings.budgets
    );
    assert!(actual.default_thinking_level_low);
}

#[test]
fn authorized_slot_selects_a_single_storage_identity() {
    use betterlite_config::loader::ConfigLoader;
    use betterlite_core::api::model_credentials::prepare_data_with_credentials;
    use betterlite_core::api::vertex_service_bindings::SLOT;
    use betterlite_models::decisions::Json;
    use betterlite_models::model_registration::JsonObject;
    use std::collections::BTreeMap;

    let env = BTreeMap::from([("GCS_BUCKET_NAME".to_owned(), "fallback".to_owned())]);
    let config = ConfigLoader {lookup: env.clone()}.load(r#"
model_list:
  - model_name: north
    litellm_params: {model: vertex_ai/gemini-2.5-flash, api_base: "https://shared.example", vertex_credentials: n.json, vertex_project: north, gcs_bucket_name: alpha}
  - model_name: south
    litellm_params: {model: vertex_ai/gemini-2.5-flash, api_base: "https://shared.example", vertex_credentials: s.json, vertex_project: south, gcs_bucket_name: beta}
"#).unwrap();
    let mut untrusted = JsonObject::from([(SLOT.to_owned(), Json::Text("0".to_owned()))]);
    let authorized = JsonObject::from([(SLOT.to_owned(), Json::Text("1".to_owned()))]);
    let snapshot = prepare_data_with_credentials(&mut untrusted, &authorized, None, true);
    let entry = file_deployment(&config, &env, snapshot.as_ref(), None).unwrap();
    assert!(untrusted.is_empty());
    assert_eq!(entry.project.as_deref(), Some("south"));
    assert_eq!(entry.credentials.unwrap().as_text(), Some("s.json"));
    assert_eq!(entry.storage.account.unwrap().expose_secret(), "s.json");
    assert_eq!(entry.storage.buckets.deployment.as_deref(), Some("beta"));
    assert_eq!(
        entry.storage.buckets.environment.as_deref(),
        Some("fallback")
    );
}
