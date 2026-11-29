#![cfg(test)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use async_trait::async_trait;
use betterlite_bedrock::signing::request::AwsSignedRequest;
use betterlite_config::rag::document::IngestionProvider;
use betterlite_core::rag::ingestion::IngestionState;
use betterlite_core::rag::ingestion::config::IngestionOptions;
use betterlite_core::rag::ingestion::ocr::OcrOperation;
use betterlite_core::rag::ingestion::store::StoreRequest;
use betterlite_core::rag::ingestion::upload::FileData;
use betterlite_rag::bedrock_ingestion::client::clock::Clock as _;
use betterlite_rag::bedrock_ingestion::client::{AwsRagResponse, AwsRagTransport};
use betterlite_rag::bedrock_provisioning::transport::HttpRagTransportError;
use betterlite_rag::s3_vectors_workflow::dimension::RagEmbedder as _;

use super::ProviderIngestion;
use super::build::{build_ingestion, raw_provider, s3_vectors, selected_provider};
use super::deps::{IdSource, SharedClock, SharedEmbedder, UuidIds};
use crate::rag_ingest_entry::SetupError;
use crate::rag_ingest_entry::pipeline::IngestSteps as _;
use crate::rag_ingest_entry::registry::deps::RagIngestDeps;
use crate::rag_ingest_entry::tests::support::{NoOcr, PageOcr, deps as test_deps};

fn options(text: &str) -> IngestionOptions {
    serde_json::from_str(text).expect("the ingest options")
}

fn provider_for(name: &str) -> IngestionProvider {
    let text = format!("{{\"vector_store\":{{\"custom_llm_provider\":\"{name}\"}}}}");
    selected_provider(&options(&text)).expect("a known provider")
}

fn built<'deps>(deps: &'deps RagIngestDeps, text: &str) -> ProviderIngestion<'deps> {
    build_ingestion(options(text), deps, None).expect("the provider builds")
}

fn openai(deps: &RagIngestDeps) -> ProviderIngestion<'_> {
    built(deps, r#"{"vector_store":{"custom_llm_provider":"openai"}}"#)
}

#[test]
fn select_defaults_to_openai_without_a_vector_store() {
    let selected = selected_provider(&options("{}")).expect("the default provider");
    assert_eq!(selected, IngestionProvider::Openai);
}

#[test]
fn select_reads_every_wire_name() {
    assert_eq!(provider_for("openai"), IngestionProvider::Openai);
    assert_eq!(provider_for("bedrock"), IngestionProvider::Bedrock);
    assert_eq!(provider_for("gemini"), IngestionProvider::Gemini);
    assert_eq!(provider_for("s3_vectors"), IngestionProvider::S3Vectors);
    assert_eq!(provider_for("vertex_ai"), IngestionProvider::VertexAi);
}

#[test]
fn select_treats_a_null_provider_as_openai() {
    let selected = selected_provider(&options(r#"{"vector_store":{"custom_llm_provider":null}}"#))
        .expect("a null provider takes the default");
    assert_eq!(selected, IngestionProvider::Openai);
}

#[test]
fn raw_provider_keeps_the_recorded_text() {
    let provider = raw_provider(&options(
        r#"{"vector_store":{"custom_llm_provider":"vertex_ai"}}"#,
    ))
    .expect("the raw provider");
    assert_eq!(provider.as_deref(), Some("vertex_ai"));
}

#[test]
fn select_rejects_an_unknown_provider() {
    let failure = selected_provider(&options(
        r#"{"vector_store":{"custom_llm_provider":"bogus"}}"#,
    ))
    .expect_err("an unsupported provider");
    assert_eq!(
        failure.to_string(),
        "Provider 'bogus' is not supported for RAG ingestion. Supported providers: openai, bedrock, gemini, s3_vectors, vertex_ai"
    );
}

#[test]
fn select_rejects_a_non_string_provider() {
    let failure = selected_provider(&options(r#"{"vector_store":{"custom_llm_provider":7}}"#))
        .expect_err("a provider of the wrong type");
    assert_eq!(
        failure.to_string(),
        "the vector_store.custom_llm_provider value must be a string"
    );
}

#[test]
fn build_openai_ingestion_reports_its_class() {
    let deps = test_deps();
    let ingestion = built(
        &deps,
        r#"{"vector_store":{"custom_llm_provider":"openai"}}"#,
    );
    assert_eq!(ingestion.provider(), IngestionProvider::Openai);
    assert_eq!(ingestion.class_name(), "OpenAIRAGIngestion");
    assert!(ingestion.supports_existing_file_id());
    assert!(ingestion.state().ingest_id.starts_with("ingest_"));
    assert_eq!(ingestion.ingest_id(), ingestion.state().ingest_id.as_str());
    assert!(!ingestion.ocr_was_used());
}

#[test]
fn build_openai_ocr_flag_follows_the_config() {
    let deps = test_deps();
    let ingestion = built(&deps, r#"{"ocr":{"model":"gpt-4o-mini"}}"#);
    assert_eq!(ingestion.provider(), IngestionProvider::Openai);
    assert!(ingestion.ocr_was_used());
}

#[tokio::test]
async fn build_openai_ocr_returns_the_page_markdown() {
    let mut deps = test_deps();
    deps.ocr = Arc::new(PageOcr);
    let ingestion = built(&deps, r#"{"ocr":{"model":"gpt-4o-mini"}}"#);
    let text = ingestion
        .ocr(Some(b"hello"), Some("text/plain"))
        .await
        .expect("the OCR page");
    assert_eq!(text.as_deref(), Some("page text"));
}

#[tokio::test]
async fn build_passes_the_router_into_the_ocr_step() {
    let mut deps = test_deps();
    deps.ocr = Arc::new(NoOcr);
    let router: Arc<dyn OcrOperation> = Arc::new(PageOcr);
    let ingestion = build_ingestion(
        options(r#"{"ocr":{"model":"gpt-4o-mini"}}"#),
        &deps,
        Some(router),
    )
    .expect("the provider builds");
    let text = ingestion
        .ocr(Some(b"hello"), Some("text/plain"))
        .await
        .expect("the router page");
    assert_eq!(text.as_deref(), Some("page text"));
}

#[tokio::test]
async fn build_s3_vectors_embed_returns_the_vectors() {
    let deps = test_deps();
    let ingestion = built(
        &deps,
        r#"{"vector_store":{"custom_llm_provider":"s3_vectors","vector_bucket_name":"bucket"}}"#,
    );
    let embeddings = ingestion
        .embed(&["hello".to_owned()])
        .await
        .expect("the embeddings");
    assert_eq!(embeddings, Some(vec![vec![0.5_f64]]));
}

#[tokio::test]
async fn build_openai_upload_ocr_chunk_call_the_state() {
    let deps = test_deps();
    let ingestion = openai(&deps);
    let file_data = FileData {
        filename: "notes.txt".to_owned(),
        content: b"hello".to_vec(),
        content_type: "text/plain".to_owned(),
    };
    let uploaded = ingestion
        .upload(Some(file_data), None, None)
        .await
        .expect("the upload");
    assert_eq!(uploaded.filename.as_deref(), Some("notes.txt"));
    assert_eq!(uploaded.file_content.as_deref(), Some(b"hello".as_slice()));
    assert_eq!(uploaded.content_type.as_deref(), Some("text/plain"));
    assert!(uploaded.existing_file_id.is_none());
    let text = ingestion
        .ocr(Some(b"hello"), Some("text/plain"))
        .await
        .expect("no OCR is configured");
    assert!(text.is_none());
    let chunks = ingestion
        .chunk(None, Some(b"hello"), false)
        .expect("the chunks");
    assert_eq!(chunks.concat(), "hello");
}

#[tokio::test]
async fn build_openai_embed_and_store_call_the_state() {
    let deps = test_deps();
    let ingestion = openai(&deps);
    let chunks = vec!["hello".to_owned()];
    let embeddings = ingestion.embed(&chunks).await.expect("no embeddings");
    assert!(embeddings.is_none());
    let stored = ingestion
        .store(StoreRequest {
            file_content: Some(b"hello".as_slice()),
            filename: Some("notes.txt"),
            content_type: Some("text/plain"),
            chunks: &chunks,
            embeddings: None,
            existing_file_id: None,
        })
        .await
        .expect("the store");
    assert_eq!(stored, (Some("vs-1".to_owned()), Some("file-1".to_owned())));
}

#[test]
fn uuid_ids_are_eight_hex_characters() {
    let id = UuidIds.hex8();
    assert_eq!(id.len(), 8);
    assert!(
        id.chars()
            .all(|character| character.is_ascii_hexdigit() && !character.is_ascii_uppercase())
    );
}

#[tokio::test]
async fn shared_embedder_forwards_every_chunk() {
    let deps = test_deps();
    let embedder = SharedEmbedder(Arc::clone(&deps.embedder));
    let embeddings = embedder
        .embed("model", vec!["first".to_owned(), "second".to_owned()])
        .await
        .expect("the embeddings");
    assert_eq!(embeddings, vec![vec![0.5_f64], vec![0.5_f64]]);
}

#[test]
fn shared_clock_forwards_to_the_port() {
    let deps = test_deps();
    let clock = SharedClock(Arc::clone(&deps.clock));
    assert_eq!(
        clock.now(),
        SystemTime::UNIX_EPOCH + Duration::from_secs(42)
    );
}

#[test]
fn build_bedrock_ingestion_reports_its_class() {
    let deps = test_deps();
    let ingestion = built(
        &deps,
        r#"{"vector_store":{"custom_llm_provider":"bedrock"}}"#,
    );
    assert_eq!(ingestion.provider(), IngestionProvider::Bedrock);
    assert_eq!(ingestion.class_name(), "BedrockRAGIngestion");
    assert!(!ingestion.supports_existing_file_id());
    assert!(ingestion.state().ingest_id.starts_with("ingest_"));
}

#[test]
fn build_gemini_ingestion_reports_its_class() {
    let deps = test_deps();
    let ingestion = built(
        &deps,
        r#"{"vector_store":{"custom_llm_provider":"gemini"}}"#,
    );
    assert_eq!(ingestion.provider(), IngestionProvider::Gemini);
    assert_eq!(ingestion.class_name(), "GeminiRAGIngestion");
    assert!(!ingestion.supports_existing_file_id());
    assert!(ingestion.state().ingest_id.starts_with("ingest_"));
}

#[test]
fn build_s3_vectors_ingestion_reports_its_class() {
    let deps = test_deps();
    let ingestion = built(
        &deps,
        r#"{"vector_store":{"custom_llm_provider":"s3_vectors","vector_bucket_name":"bucket"}}"#,
    );
    assert_eq!(ingestion.provider(), IngestionProvider::S3Vectors);
    assert_eq!(ingestion.class_name(), "S3VectorsRAGIngestion");
    assert!(!ingestion.supports_existing_file_id());
    assert!(ingestion.state().ingest_id.starts_with("ingest_"));
}

#[test]
fn build_rejects_a_missing_s3_vectors_bucket() {
    let deps = test_deps();
    let failure = build_ingestion(
        options(r#"{"vector_store":{"custom_llm_provider":"s3_vectors"}}"#),
        &deps,
        None,
    )
    .err()
    .expect("a missing bucket is a setup error");
    assert!(matches!(failure, SetupError::S3Vectors(_)));
}

#[test]
fn build_rejects_a_wrong_typed_vector_store_key() {
    let deps = test_deps();
    let failure = build_ingestion(
        options(r#"{"vector_store":{"custom_llm_provider":"s3_vectors","dimension":"big"}}"#),
        &deps,
        None,
    )
    .err()
    .expect("a wrong-typed dimension is a setup error");
    assert!(matches!(failure, SetupError::Options(_)));
}

#[test]
fn build_vertex_ingestion_reports_its_class() {
    let deps = test_deps();
    let ingestion = built(
        &deps,
        r#"{"vector_store":{"custom_llm_provider":"vertex_ai"}}"#,
    );
    assert_eq!(ingestion.provider(), IngestionProvider::VertexAi);
    assert_eq!(ingestion.class_name(), "VertexAIRAGIngestion");
    assert!(!ingestion.supports_existing_file_id());
    assert!(ingestion.state().ingest_id.starts_with("ingest_"));
}

struct RecordingIds {
    calls: Arc<AtomicUsize>,
}

impl IdSource for RecordingIds {
    fn hex8(&self) -> String {
        self.calls.fetch_add(1, Ordering::Relaxed);
        "deadbeef".to_owned()
    }
}

#[tokio::test]
async fn build_bedrock_ingestion_carries_the_id_source() {
    let deps = test_deps();
    let ingestion = built(
        &deps,
        r#"{"vector_store":{"custom_llm_provider":"bedrock"}}"#,
    );
    let ProviderIngestion::Bedrock(_, ingest) = ingestion else {
        panic!("the bedrock arm builds a BedrockIngest");
    };
    let provisioner = ingest.provisioner.lock().await;
    assert_eq!(provisioner.unique_id.as_str(), "deadbeef");
}

#[test]
fn build_s3_vectors_ingestion_asks_the_id_source() {
    let mut deps = test_deps();
    let calls = Arc::new(AtomicUsize::new(0));
    let ids: Arc<dyn IdSource> = Arc::new(RecordingIds {
        calls: Arc::clone(&calls),
    });
    deps.ids = ids;
    let ingestion = built(
        &deps,
        r#"{"vector_store":{"custom_llm_provider":"s3_vectors","vector_bucket_name":"bucket"}}"#,
    );
    assert_eq!(ingestion.provider(), IngestionProvider::S3Vectors);
    assert_eq!(calls.load(Ordering::Relaxed), 1);
}

struct FixedTransport;

#[async_trait]
impl AwsRagTransport for FixedTransport {
    type Error = HttpRagTransportError;

    async fn send(&self, _request: AwsSignedRequest) -> Result<AwsRagResponse, Self::Error> {
        Ok(AwsRagResponse {
            status: 200,
            body: b"{}".to_vec(),
        })
    }
}

#[tokio::test]
async fn build_s3_vectors_workflow_generates_its_index_from_the_id() {
    let deps = test_deps();
    let options = options(
        r#"{"vector_store":{"custom_llm_provider":"s3_vectors","vector_bucket_name":"bucket"}}"#,
    );
    let state =
        IngestionState::new(options, None, deps.ingestion_ports()).expect("the ingest state");
    let workflow = s3_vectors(&state, &deps, FixedTransport).expect("the S3 Vectors workflow");
    let resolved = workflow
        .ensure_config_initialized()
        .await
        .expect("the index resolves");
    assert_eq!(resolved.index_name, "litellm-index-deadbeef");
}
