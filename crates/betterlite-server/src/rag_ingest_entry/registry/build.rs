use std::sync::Arc;

use betterlite_config::rag::document::IngestionProvider;
use betterlite_config::rag::document::ingest::{
    S3VectorsVectorStoreOptions, VertexAIVectorStoreOptions,
};
use betterlite_core::rag::document::provider::get_ingestion_class;
use betterlite_core::rag::gemini_ingestion::GeminiIngestion;
use betterlite_core::rag::ingestion::IngestionState;
use betterlite_core::rag::ingestion::config::{IngestionOptions, VectorStoreConfig};
use betterlite_core::rag::ingestion::ocr::OcrOperation;
use betterlite_core::rag::openai_ingestion::OpenAiIngestion;
use betterlite_core::rag::vertex_ingestion::VertexIngestion;
use betterlite_core::rag::vertex_ingestion::ports::VertexIngestionPorts;
use betterlite_rag::bedrock_ingestion::client::BedrockRagClients;
use betterlite_rag::bedrock_ingestion::settings::BedrockRagSettings;
use betterlite_rag::bedrock_ingestion::state::BedrockRagState;
use betterlite_rag::bedrock_provisioning::ingest::BedrockIngest;
use betterlite_rag::bedrock_provisioning::provision::BedrockProvisioner;
use betterlite_rag::bedrock_provisioning::transport::HttpRagTransport;
use betterlite_rag::s3_vectors_workflow::settings::S3VectorsSettings;
use betterlite_rag::s3_vectors_workflow::workflow::S3VectorsWorkflow;
use betterlite_rag::s3_vectors_workflow::workflow::signed::SignedS3Vectors;
use serde::de::DeserializeOwned;
use tokio::sync::Mutex;

use crate::rag_ingest_entry::SetupError;
use crate::rag_ingest_entry::registry::ProviderIngestion;
use crate::rag_ingest_entry::registry::deps::{
    RagIngestDeps, SharedClock, SharedEmbedder, SharedResolver,
};
use crate::rag_store_ports::gemini;

// the record's custom_llm_provider exactly as stored, which is what aingest hands to exception_type
#[must_use]
pub fn raw_provider(options: &IngestionOptions) -> Result<Option<String>, SetupError> {
    let Some(vector_store) = options.vector_store.as_ref() else {
        return Ok(None);
    };
    let Some(raw) = vector_store.get("custom_llm_provider") else {
        return Ok(None);
    };
    serde_json::from_str(raw.get())
        .map(Some)
        .map_err(|_| SetupError::ProviderValue)
}

// _execute_ingest_pipeline's provider line: a missing provider means "openai"
#[must_use]
pub fn selected_provider(options: &IngestionOptions) -> Result<IngestionProvider, SetupError> {
    let provider = raw_provider(options)?;
    Ok(get_ingestion_class(
        provider.as_deref().unwrap_or("openai"),
    )?)
}

// _execute_ingest_pipeline's construction half, one variant per provider
#[must_use]
pub fn build_ingestion(
    options: IngestionOptions,
    deps: &RagIngestDeps,
    router: Option<Arc<dyn OcrOperation>>,
) -> Result<ProviderIngestion<'_>, SetupError> {
    let provider = selected_provider(&options)?;
    let state = IngestionState::new(options.clone(), router.clone(), deps.ingestion_ports())?;
    match provider {
        IngestionProvider::Openai => Ok(ProviderIngestion::OpenAi(Box::new(openai(state, deps)))),
        IngestionProvider::Bedrock => {
            let ingest = bedrock(&state, deps)?;
            Ok(ProviderIngestion::Bedrock(
                Box::new(state),
                Box::new(ingest),
            ))
        }
        IngestionProvider::Gemini => Ok(ProviderIngestion::Gemini(Box::new(gemini(state, deps)?))),
        IngestionProvider::S3Vectors => {
            let workflow = s3_vectors(&state, deps)?;
            Ok(ProviderIngestion::S3Vectors(
                Box::new(state),
                Box::new(workflow),
            ))
        }
        IngestionProvider::VertexAi => {
            let ingestion = vertex(&state, options, router, deps)?;
            Ok(ProviderIngestion::Vertex(
                Box::new(state),
                Box::new(ingestion),
            ))
        }
    }
}

fn openai(state: IngestionState, deps: &RagIngestDeps) -> OpenAiIngestion {
    OpenAiIngestion {
        state,
        vector_store: Arc::clone(&deps.openai_store),
        vector_file: Arc::clone(&deps.openai_vector_file),
        file_upload: Arc::clone(&deps.openai_file_upload),
    }
}

// the provider reads its own key and base URL from the environment at construction, like GeminiIngestion's __init__
fn gemini(state: IngestionState, deps: &RagIngestDeps) -> Result<GeminiIngestion, SetupError> {
    Ok(GeminiIngestion {
        state,
        defaults: gemini::defaults(&deps.environment)?,
        transport: Arc::clone(&deps.gemini),
    })
}

fn bedrock<'deps>(
    state: &IngestionState,
    deps: &'deps RagIngestDeps,
) -> Result<BedrockIngest<'deps, HttpRagTransport>, SetupError> {
    let settings = BedrockRagSettings::from_vector_store_config(
        &state.vector_store_config,
        &deps.environment,
    )?;
    let rag_state = BedrockRagState::new(&settings);
    let clients = BedrockRagClients {
        settings,
        resolver: Box::new(SharedResolver(Arc::clone(&deps.aws_credentials))),
        clock: Box::new(SharedClock(Arc::clone(&deps.clock))),
        transport: rag_transport(deps),
    };
    let provisioner = BedrockProvisioner {
        clients,
        state: rag_state,
        ingest_name: state.ingest_name.clone(),
        unique_id: deps.ids.hex8(),
        initialized: false,
    };
    Ok(BedrockIngest {
        provisioner: Mutex::new(provisioner),
    })
}

fn s3_vectors<'deps>(
    state: &IngestionState,
    deps: &'deps RagIngestDeps,
) -> Result<S3VectorsWorkflow<SignedS3Vectors<'deps, HttpRagTransport>, SharedEmbedder>, SetupError>
{
    let vector: S3VectorsVectorStoreOptions = decode_config(&state.vector_store_config)?;
    let settings = S3VectorsSettings::from_vector_store_config(
        &vector,
        state.embedding_config.clone(),
        &deps.environment,
    )?;
    let api = SignedS3Vectors::new(
        &settings,
        Box::new(SharedResolver(Arc::clone(&deps.aws_credentials))),
        Box::new(SharedClock(Arc::clone(&deps.clock))),
        rag_transport(deps),
    );
    Ok(S3VectorsWorkflow::new(
        settings,
        api,
        SharedEmbedder(Arc::clone(&deps.embedder)),
        deps.ids.hex8(),
    ))
}

fn vertex(
    state: &IngestionState,
    options: IngestionOptions,
    router: Option<Arc<dyn OcrOperation>>,
    deps: &RagIngestDeps,
) -> Result<VertexIngestion, SetupError> {
    // VertexIngestion owns a second state, because its own pipeline state field is private
    let vertex_state = IngestionState::new(options, router, deps.ingestion_ports())?;
    let vertex_options: VertexAIVectorStoreOptions = decode_config(&state.vector_store_config)?;
    let ports = VertexIngestionPorts {
        token: Arc::clone(&deps.vertex_token),
        http: Arc::clone(&deps.vertex_http),
    };
    Ok(VertexIngestion::new(
        vertex_state,
        vertex_options,
        &deps.vertex_settings,
        ports,
    ))
}

fn rag_transport(deps: &RagIngestDeps) -> HttpRagTransport {
    HttpRagTransport {
        client: Arc::clone(&deps.transport.client),
    }
}

// the state's merged config as the provider's typed options, so a key of the wrong type names itself
fn decode_config<T: DeserializeOwned>(config: &VectorStoreConfig) -> Result<T, SetupError> {
    let text = serde_json::to_string(config).map_err(SetupError::Options)?;
    serde_json::from_str(&text).map_err(SetupError::Options)
}
