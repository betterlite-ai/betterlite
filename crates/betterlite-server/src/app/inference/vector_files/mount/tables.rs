use betterlite_bedrock::vector_stores::config as bedrock;
use betterlite_context::resource_config_selection::vector_stores::{
    VectorStoreFilesConfigTag, VectorStoresConfigTag,
};
use betterlite_core::api::vector_endpoint_access::VectorEndpointTables;
use betterlite_foundry::vector_stores::environment as azure_ai;
use betterlite_openai::api::vector_store_records::records::vector::VectorStoreIndexEndpoints;
use betterlite_openai::{
    milvus_vector_store, mongodb_vector_store, ragflow_vector_store, vector_stores,
};
use betterlite_provider::api::vector_store_contracts::config::VectorStoreConfig as _;
use betterlite_rag::s3_vectors_search::config as s3_vectors;
use betterlite_rag::valkey_vector_store::config::ValkeyVectorStoreConfig;
use betterlite_vertex::{studio_file_search, vertex_discovery_search, vertex_rag_store};

// LiteLLM's Azure OpenAI and PG Vector configs inherit OpenAI's table; Valkey's direct config has none
pub struct ProviderEndpointTables;

impl VectorEndpointTables for ProviderEndpointTables {
    fn store_endpoints(&self, config: VectorStoresConfigTag) -> VectorStoreIndexEndpoints {
        match config {
            VectorStoresConfigTag::OpenAI
            | VectorStoresConfigTag::AzureOpenAI
            | VectorStoresConfigTag::PGVector => vector_stores::store_endpoints(),
            VectorStoresConfigTag::Vertex => vertex_rag_store::authorization::endpoints(),
            VectorStoresConfigTag::VertexSearchAPI => {
                vertex_discovery_search::authorization::endpoints()
            }
            VectorStoresConfigTag::Bedrock => bedrock::capabilities().endpoints,
            VectorStoresConfigTag::AzureAI => azure_ai::endpoints_by_type(),
            VectorStoresConfigTag::Milvus => milvus_vector_store::endpoints(),
            VectorStoresConfigTag::Gemini => studio_file_search::config::capabilities().endpoints,
            VectorStoresConfigTag::RAGFlow => ragflow_vector_store::endpoints(),
            VectorStoresConfigTag::S3Vectors => s3_vectors::endpoints_by_type(),
            VectorStoresConfigTag::Valkey => ValkeyVectorStoreConfig.endpoints_by_type(),
            VectorStoresConfigTag::MongoDB => mongodb_vector_store::environment::endpoints(),
        }
    }

    fn file_endpoints(&self, config: VectorStoreFilesConfigTag) -> VectorStoreIndexEndpoints {
        match config {
            VectorStoreFilesConfigTag::OpenAI => vector_stores::file_endpoints(),
        }
    }
}
