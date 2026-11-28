use betterlite_config::rag::document::IngestionProvider;
use betterlite_core::rag::ingestion::config::IngestionOptions;

use super::ProviderIngestion;
use super::build::{build_ingestion, selected_provider};
use crate::rag_ingest_entry::registry::deps::RagIngestDeps;
use crate::rag_ingest_entry::tests::support::deps as test_deps;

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
