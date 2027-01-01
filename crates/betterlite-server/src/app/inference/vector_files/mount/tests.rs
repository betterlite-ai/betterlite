#![cfg(test)]

use betterlite_context::resource_config_selection::vector_stores::{
    VectorStoreFilesConfigTag, VectorStoresConfigTag,
};
use betterlite_core::api::vector_endpoint_access::VectorEndpointTables as _;
use rstest::rstest;

use super::tables::ProviderEndpointTables;

mod routes;

// LiteLLM's tables are lists of (method, path) pairs; a missing list reads as an empty one
fn pairs(routes: Option<&[(String, String)]>) -> Vec<(&str, &str)> {
    routes
        .unwrap_or_default()
        .iter()
        .map(|(method, path)| (method.as_str(), path.as_str()))
        .collect()
}

#[rstest]
#[case::openai(VectorStoresConfigTag::OpenAI)]
#[case::azure_openai(VectorStoresConfigTag::AzureOpenAI)]
#[case::pg_vector(VectorStoresConfigTag::PGVector)]
fn openai_store_tags_answer_openais_table(#[case] tag: VectorStoresConfigTag) {
    let endpoints = ProviderEndpointTables.store_endpoints(tag);
    assert_eq!(
        pairs(endpoints.read.as_deref()),
        [("GET", "/vector_stores/{index_name}/search")]
    );
    assert_eq!(
        pairs(endpoints.write.as_deref()),
        [("POST", "/vector_stores")]
    );
}

#[test]
fn openai_file_tag_answers_openais_file_table() {
    let endpoints = ProviderEndpointTables.file_endpoints(VectorStoreFilesConfigTag::OpenAI);
    assert_eq!(
        pairs(endpoints.read.as_deref()),
        [
            ("GET", "/vector_stores/{vector_store_id}/files"),
            ("GET", "/vector_stores/{vector_store_id}/files/{file_id}"),
            (
                "GET",
                "/vector_stores/{vector_store_id}/files/{file_id}/content"
            ),
        ]
    );
    assert_eq!(
        pairs(endpoints.write.as_deref()),
        [
            ("POST", "/vector_stores/{vector_store_id}/files"),
            ("POST", "/vector_stores/{vector_store_id}/files/{file_id}"),
            ("DELETE", "/vector_stores/{vector_store_id}/files/{file_id}"),
        ]
    );
}

#[rstest]
#[case::bedrock(
    VectorStoresConfigTag::Bedrock,
    &[("POST", "/knowledgebases/{knowledge_base_id}/retrieve")],
    &[]
)]
#[case::mongodb(VectorStoresConfigTag::MongoDB, &[], &[])]
#[case::ragflow(VectorStoresConfigTag::RAGFlow, &[], &[])]
#[case::valkey(VectorStoresConfigTag::Valkey, &[], &[])]
fn other_store_tags_answer_their_own_table(
    #[case] tag: VectorStoresConfigTag,
    #[case] read: &[(&str, &str)],
    #[case] write: &[(&str, &str)],
) {
    let endpoints = ProviderEndpointTables.store_endpoints(tag);
    assert_eq!(pairs(endpoints.read.as_deref()), read);
    assert_eq!(pairs(endpoints.write.as_deref()), write);
}
