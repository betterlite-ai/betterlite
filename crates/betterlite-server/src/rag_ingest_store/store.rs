use std::sync::Arc;

use betterlite_auth::auth_key_lookup::KeyIdentity;
use betterlite_logging::private_json::error::PrivateJsonError;
use betterlite_logging::private_json::safe_json::{DEFAULT_MAX_RECURSE_DEPTH, safe_dumps};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_rag::bedrock_ingestion::client::clock::Clock;
use chrono::{DateTime, Utc};
use thiserror::Error;

use super::entry::{FileMetadataEntry, IngestedFile, UploadedFileInfo, build_file_metadata_entry};
use super::rows::{NewVectorStoreRow, RowError, StoredMetadata, VectorStoreRows};

const OPENAI: &str = "openai";
const DEFAULT_NAME_PREFIX: &str = "RAG Vector Store - ";
const DEFAULT_DESCRIPTION: &str = "Created via RAG ingest endpoint";
const DEFAULT_LABEL: &str = "Unknown";
const NAME_PREFIX_CHARS: usize = 8;

// _save_vector_store_to_db_from_rag_ingest's arguments besides the two injected dependencies
pub struct SaveCall<'call> {
    pub ingested: &'call IngestedFile,
    pub options: &'call JsonObject,
    pub auth: &'call KeyIdentity,
    pub file: Option<&'call UploadedFileInfo>,
    pub file_url: Option<&'call str>,
    pub store_is_managed: bool,
}

pub struct RagIngestStore {
    pub rows: Arc<dyn VectorStoreRows>,
    pub clock: Arc<dyn Clock>,
}

impl RagIngestStore {
    // the ingest already succeeded, so a failed save is logged and nothing else (endpoints.py:386-388)
    pub async fn save(&self, call: SaveCall<'_>) {
        let Some(vector_store_id) = call.ingested.vector_store_id.as_deref() else {
            tracing::warn!("Vector store ID is None or not a string, skipping database save");
            return;
        };
        if let Err(error) = self.save_ingested(&call, vector_store_id).await {
            tracing::error!("Failed to save vector store {vector_store_id} to database: {error}");
        }
    }

    async fn save_ingested(
        &self,
        call: &SaveCall<'_>,
        vector_store_id: &str,
    ) -> Result<(), SaveError> {
        let config = vector_store_config(call.options);
        let entry = build_file_metadata_entry(
            call.ingested.file_id.as_deref(),
            call.file,
            call.file_url,
            DateTime::<Utc>::from(self.clock.now()),
        );
        let Some(found) = self.rows.find(vector_store_id).await? else {
            if call.store_is_managed {
                tracing::info!(
                    "Vector store {vector_store_id} is config-registered, skipping database save"
                );
                return Ok(());
            }
            return self.create(call, vector_store_id, &config, entry).await;
        };
        tracing::info!("Vector store {vector_store_id} already exists, appending file to metadata");
        self.append(found.vector_store_metadata, vector_store_id, entry)
            .await
    }

    async fn create(
        &self,
        call: &SaveCall<'_>,
        vector_store_id: &str,
        config: &JsonObject,
        entry: FileMetadataEntry,
    ) -> Result<(), SaveError> {
        tracing::info!("Saving newly created vector store {vector_store_id} to database");
        let mut metadata = JsonObject::new();
        metadata.insert(
            "ingested_files".to_owned(),
            Json::List(vec![entry.into_json()]),
        );
        let litellm_params = provider_specific_params(config);
        let store = custom_store_params(call.options);
        let row = NewVectorStoreRow {
            vector_store_id: vector_store_id.to_owned(),
            custom_llm_provider: non_empty_text(config, "custom_llm_provider")
                .unwrap_or(OPENAI)
                .to_owned(),
            vector_store_name: store
                .and_then(|params| non_empty_text(params, "vector_store_name"))
                .map_or_else(|| default_name(vector_store_id), str::to_owned),
            vector_store_description: store
                .and_then(|params| non_empty_text(params, "vector_store_description"))
                .unwrap_or(DEFAULT_DESCRIPTION)
                .to_owned(),
            vector_store_metadata: metadata,
            litellm_params: if litellm_params.is_empty() {
                None
            } else {
                Some(litellm_params)
            },
            team_id: call.auth.team_id.clone(),
            user_id: call.auth.user_id.clone(),
        };
        self.rows.create(row).await?;
        tracing::info!("Vector store {vector_store_id} saved to database successfully");
        Ok(())
    }

    async fn append(
        &self,
        stored: Option<StoredMetadata>,
        vector_store_id: &str,
        entry: FileMetadataEntry,
    ) -> Result<(), SaveError> {
        let label = file_label(&entry);
        let entry_json = entry.into_json();
        let mut metadata = metadata_object(stored)?;
        let files = match metadata.get("ingested_files") {
            Some(Json::List(items)) => {
                let mut files = items.clone();
                files.push(entry_json);
                files
            }
            Some(
                Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_),
            )
            | None => vec![entry_json],
        };
        metadata.insert("ingested_files".to_owned(), Json::List(files));
        let metadata_json = safe_dumps(&metadata, DEFAULT_MAX_RECURSE_DEPTH, None)?;
        self.rows
            .replace_metadata(vector_store_id, metadata_json)
            .await?;
        tracing::info!("Added file {label} to vector store {vector_store_id} metadata");
        Ok(())
    }
}

// the vector_store record the options carry; a record without a provider is the openai variant
fn vector_store_config(options: &JsonObject) -> JsonObject {
    match options.get("vector_store") {
        Some(Json::Object(config)) => config.clone(),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => JsonObject::new(),
    }
}

// litellm_vector_store_params holds the custom name and description
fn custom_store_params(options: &JsonObject) -> Option<&JsonObject> {
    match options.get("litellm_vector_store_params") {
        Some(Json::Object(params)) => Some(params),
        Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_))
        | None => None,
    }
}

// every vector_store field but the provider and the id that is not null, api_key's real value included
fn provider_specific_params(config: &JsonObject) -> JsonObject {
    config
        .iter()
        .filter(|(key, _)| !matches!(key.as_str(), "custom_llm_provider" | "vector_store_id"))
        .filter(|(_, value)| !matches!(value, Json::Null))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

// a string field Python's `or` treats as truthy: an empty string falls to the default like a missing one
fn non_empty_text<'fields>(fields: &'fields JsonObject, key: &str) -> Option<&'fields str> {
    match fields.get(key) {
        Some(Json::Text(text)) if !text.is_empty() => Some(text),
        Some(
            Json::Null
            | Json::Bool(_)
            | Json::Number(_)
            | Json::Text(_)
            | Json::List(_)
            | Json::Object(_),
        )
        | None => None,
    }
}

// custom_vector_store_name or f"RAG Vector Store - {vector_store_id[:8]}"
fn default_name(vector_store_id: &str) -> String {
    let prefix: String = vector_store_id.chars().take(NAME_PREFIX_CHARS).collect();
    format!("{DEFAULT_NAME_PREFIX}{prefix}")
}

// existing_vector_store.vector_store_metadata or {}: text that is not empty is parsed
fn metadata_object(stored: Option<StoredMetadata>) -> Result<JsonObject, SaveError> {
    match stored {
        None => Ok(JsonObject::new()),
        Some(StoredMetadata::Object(fields)) => Ok(fields),
        Some(StoredMetadata::Text(json)) => {
            if json.is_empty() {
                return Ok(JsonObject::new());
            }
            serde_json::from_str::<JsonObject>(&json).map_err(SaveError::Stored)
        }
    }
}

// file_entry.get("filename") or file_entry.get("file_url"), with Unknown when neither is set
fn file_label(entry: &FileMetadataEntry) -> String {
    match (entry.filename.as_deref(), entry.file_url.as_deref()) {
        (Some(name), _) if !name.is_empty() => name.to_owned(),
        (_, Some(url)) if !url.is_empty() => url.to_owned(),
        _ => DEFAULT_LABEL.to_owned(),
    }
}

#[derive(Debug, Error)]
pub enum SaveError {
    #[error(transparent)]
    Rows(#[from] RowError),
    #[error(transparent)]
    Serialize(#[from] PrivateJsonError),
    #[error("the stored vector store metadata is not a JSON object")]
    Stored(#[source] serde_json::Error),
}
