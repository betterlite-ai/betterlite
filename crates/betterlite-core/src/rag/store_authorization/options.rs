use betterlite_openai::openai_base_config::Object;
use thiserror::Error;

use crate::api::vector_store_access::store::ManagedVectorStore;
use crate::rag::document::provider::get_ingestion_class;

pub const MANAGED_STORE_CALLER_OPTIONS: [&str; 7] = [
    "vector_store_id",
    "data_source_id",
    "wait_for_ingestion",
    "ingestion_timeout",
    "custom_metadata",
    "file_description",
    "max_embedding_requests_per_min",
];

#[derive(Debug, Error)]
pub enum ProjectionError {
    #[error("invalid managed vector store settings")]
    Registration(#[from] serde_json::Error),
}

pub struct IngestOptions(Object);

impl AsRef<Object> for IngestOptions {
    fn as_ref(&self) -> &Object {
        &self.0
    }
}

// The route supplies vector_search_routes::registry::registration from the server crate.
pub fn merge_ingest_options(
    caller: &Object,
    store: Option<&ManagedVectorStore>,
    registration: fn(&ManagedVectorStore) -> Result<Object, serde_json::Error>,
) -> Result<IngestOptions, ProjectionError> {
    let Some(managed) = store else {
        return Ok(IngestOptions(caller.clone()));
    };
    let mut options: Object = caller
        .iter()
        .filter(|(key, _value)| MANAGED_STORE_CALLER_OPTIONS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    options.extend(
        registration(managed)?
            .into_iter()
            .filter(|(_key, value)| !value.is_null()),
    );
    Ok(IngestOptions(options))
}

#[must_use]
pub fn ingest_provider_error(options: &Object) -> Option<String> {
    let provider = match options.get("custom_llm_provider") {
        None => "openai",
        Some(value) => {
            let Some(name) = value.as_str() else {
                return Some(String::from("custom_llm_provider must be a string"));
            };
            name
        }
    };
    get_ingestion_class(provider)
        .err()
        .map(|error| error.to_string())
}
