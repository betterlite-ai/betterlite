#![cfg(test)]

use std::future::ready;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use betterlite_config::sections::vertex_schema_shaping::Settings;
use betterlite_models::catalog::BundledCatalog;
use betterlite_openai::files::records::{CreatePurpose, FileKind, FileObject, FilesPurpose};
use betterlite_prompts::arguments::json::{Json, Object};
use betterlite_vertex::google_native_content::request::GenerateContentRequest;
use betterlite_vertex::vertex_agent_engine::error::AgentEngineError;
use betterlite_vertex::vertex_rag_ingest::chunking::ChunkDefaults;
use betterlite_vertex::vertex_rag_ingest::execution::{StoreLimits, StoreRequest, VertexRagIngest};
use betterlite_vertex::vertex_rag_ingest::options::RagIngestSettings;
use betterlite_vertex::vertex_rag_ingest::ports::{
    CorpusImport, ImportFuture, ImportOutcome, ImportRequest, NativeFileUpload, SubmitFuture,
    UploadFuture, UploadRequest,
};
use http::Method;
use rstest::rstest;

use super::{deployment, support::Fixture};
use crate::api::file_contracts::{FilePrepared, FileRequest};
use crate::operation::{OperationRequest, OperationResult};
use crate::prepared::PreparedRequest;
use crate::vertex_service_dispatch::native::{Generation, NativeError, ServiceOperation};
use crate::vertex_service_dispatch::{VertexServiceRequest, VertexServiceResult};

#[tokio::test]
async fn rejects_generic_input_or_preparation_before_lookup() {
    let fixture = Fixture::new(&[]);
    let services = fixture.services();
    let prepared = PreparedRequest::VertexService(deployment("a", "project"));
    let op = ServiceOperation::AgentEngine {
        model: "agent_engine/7",
    };
    let generic = OperationRequest::File(FileRequest);
    assert!(matches!(
        services.execute(&generic, &prepared, op).await,
        Err(NativeError::Unsupported)
    ));
    let wrong = PreparedRequest::File(FilePrepared);
    let agent = ServiceOperation::AgentEngine {
        model: "agent_engine/8",
    };
    assert!(matches!(
        services
            .execute(
                &OperationRequest::VertexService(VertexServiceRequest),
                &wrong,
                agent
            )
            .await,
        Err(NativeError::Unsupported)
    ));
    assert!(fixture.executor.loads().is_empty());
    assert!(fixture.transport.seen().is_empty());
}

#[tokio::test]
async fn agent_target_uses_the_deployment_and_exposes_native_errors() {
    let fixture = Fixture::new(&[]);
    let mut entry = deployment("a", "project");
    entry.location = Some("us-west1".to_owned());
    let services = fixture.services();
    let selected = PreparedRequest::VertexService(entry.clone());
    let op = ServiceOperation::AgentEngine {
        model: "agent_engine/7",
    };
    let result = services
        .execute(
            &OperationRequest::VertexService(VertexServiceRequest),
            &selected,
            op,
        )
        .await
        .unwrap();
    let OperationResult::VertexService(VertexServiceResult::AgentEngine(config)) = result else {
        panic!("expected an Agent Engine configuration");
    };
    assert_eq!(
        config.url,
        "https://us-west1-aiplatform.googleapis.com/v1beta1/projects/project/locations/us-west1/reasoningEngines/7:streamQuery"
    );
    assert_eq!(config.supported, ["user"]);
    entry.project = None;
    let missing = PreparedRequest::VertexService(entry);
    let short = ServiceOperation::AgentEngine { model: "9" };
    assert!(matches!(
        services
            .execute(
                &OperationRequest::VertexService(VertexServiceRequest),
                &missing,
                short
            )
            .await,
        Err(NativeError::Agent(AgentEngineError::ProjectRequired))
    ));
    assert!(fixture.transport.seen().is_empty());
}

#[tokio::test]
async fn native_content_sends_vertex_body_and_projects_citations() {
    let fixture = Fixture::new(&[(
        200,
        r#"{"candidates":[{"citationMetadata":{"citationSources":[{"uri":"gs://bucket/a"}]}}]}"#,
    )]);
    let prepared = PreparedRequest::VertexService(deployment("a", "p"));
    let catalog = BundledCatalog::default().get();
    let call = GenerateContentRequest {
        model: "gemini-2.5-flash".to_owned(),
        contents: Json::Text("hi".to_owned()),
        tools: Json::List(Vec::new()),
        generation_config: Object::new(),
        system_instruction: Json::Null,
    };
    let operation = ServiceOperation::Generate(Generation {
        request: &call,
        schema: &Settings::default(),
        catalog: &catalog,
        deadline: Duration::from_secs(8),
    });
    let result = fixture
        .services()
        .execute(
            &OperationRequest::VertexService(VertexServiceRequest),
            &prepared,
            operation,
        )
        .await
        .unwrap();
    let OperationResult::VertexService(VertexServiceResult::Generated(answer)) = result else {
        panic!("expected a generated reply");
    };
    let expected: Object = serde_json::from_str(
        r#"{"candidates":[{"citationMetadata":{"citations":[{"uri":"gs://bucket/a"}]}}]}"#,
    )
    .unwrap();
    assert_eq!(answer.response.wire, expected);
    assert_eq!(answer.status, 200);
    let calls = fixture.transport.seen();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].method, Method::POST);
    assert_eq!(calls[0].deadline, Duration::from_secs(8));
    assert_eq!(calls[0].authorization, "Bearer tok-a");
    assert!(calls[0].sensitive);
    assert_eq!(
        calls[0].url,
        "https://us-central1-aiplatform.googleapis.com/v1beta1/projects/p/locations/us-central1/publishers/google/models/gemini-2.5-flash:generateContent"
    );
    assert_eq!(
        calls[0].body.as_slice(),
        br#"{"model":"gemini-2.5-flash","contents":"hi"}"#
    );
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<&'static str>>>);

impl NativeFileUpload for Recorder {
    fn upload(&self, request: UploadRequest) -> UploadFuture<'_> {
        assert_eq!(request.file.data, b"record");
        assert_eq!(request.purpose, CreatePurpose::Assistants);
        assert_eq!(request.bucket, "docs");
        assert_eq!(request.project, "p");
        self.0.lock().unwrap().push("upload");
        Box::pin(ready(Ok(FileObject {
            id: "gs://docs/a".to_owned(),
            bytes: 6,
            created_at: 4,
            filename: "a".to_owned(),
            object: FileKind::File,
            purpose: FilesPurpose::Assistants,
            status: None,
            expires_at: None,
            status_details: None,
        })))
    }
}

impl CorpusImport for Recorder {
    type Handle = String;

    fn submit(&self, request: ImportRequest) -> SubmitFuture<'_, String> {
        assert_eq!(request.gcs_uri, "gs://docs/a");
        self.0.lock().unwrap().push("submit");
        Box::pin(ready(Ok(request.corpus)))
    }

    fn wait(&self, handle: String) -> ImportFuture<'_> {
        assert_eq!(handle, "projects/p/locations/us-central1/ragCorpora/9");
        self.0.lock().unwrap().push("wait");
        Box::pin(ready(Ok(ImportOutcome {
            imported_rag_files_count: 1,
        })))
    }
}

#[rstest]
#[case::wait(true, &["upload","submit","wait"])]
#[case::no_wait(false, &["upload"])]
#[tokio::test]
async fn ingestion_keeps_upload_before_optional_import(
    #[case] wait_for_import: bool,
    #[case] expected: &[&str],
) {
    let recorder = Recorder::default();
    let settings = RagIngestSettings {
        corpus_id: "9".to_owned(),
        corpus_name: "projects/p/locations/us-central1/ragCorpora/9".to_owned(),
        bucket: "docs".to_owned(),
        project: "p".to_owned(),
        location: "us-central1".to_owned(),
        credentials: None,
        wait_for_import,
        import_timeout: Duration::from_secs(5),
        chunking_strategy: None,
    };
    let provider = VertexRagIngest::new(
        settings,
        ChunkDefaults::LITELLM,
        StoreLimits::default(),
        recorder.clone(),
        recorder.clone(),
    );
    let request = StoreRequest {
        file_content: Some(b"record"),
        filename: Some("a"),
        content_type: None,
        chunks: &[],
        embeddings: None,
        existing_file_id: None,
    };
    let op = ServiceOperation::Ingest {
        provider: &provider,
        request,
    };
    let fixture = Fixture::new(&[]);
    let prepared = PreparedRequest::VertexService(deployment("a", "p"));
    let reply = fixture
        .services()
        .execute(
            &OperationRequest::VertexService(VertexServiceRequest),
            &prepared,
            op,
        )
        .await
        .unwrap();
    let OperationResult::VertexService(VertexServiceResult::Ingested(outcome)) = reply else {
        panic!("expected an ingestion receipt");
    };
    assert_eq!(outcome.file_id.as_deref(), Some("gs://docs/a"));
    assert_eq!(outcome.corpus_id.as_deref(), Some("9"));
    assert_eq!(*recorder.0.lock().unwrap(), expected);
}
