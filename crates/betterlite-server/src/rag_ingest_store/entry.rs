use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use chrono::{DateTime, Utc};
use serde::Serialize;
use serde_json::Number;

// the two fields LiteLLM reads from the ingest response (endpoints.py:226,292)
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IngestedFile {
    pub file_id: Option<String>,
    pub vector_store_id: Option<String>,
}

// _build_file_metadata_entry's file_data tuple: the filename, the content's byte length and its type
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedFileInfo {
    pub filename: String,
    pub size: u64,
    pub content_type: String,
}

// the entry LiteLLM stores in vector_store_metadata: four keys always, the other two only when known
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileMetadataEntry {
    pub file_id: Option<String>,
    pub filename: Option<String>,
    pub file_url: Option<String>,
    pub ingested_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
}

impl FileMetadataEntry {
    // the entry as the JSON object the metadata holds, in LiteLLM's key order
    #[must_use]
    pub fn into_json(self) -> Json {
        let mut fields = JsonObject::new();
        fields.insert("file_id".to_owned(), optional_text(self.file_id));
        fields.insert("filename".to_owned(), optional_text(self.filename));
        fields.insert("file_url".to_owned(), optional_text(self.file_url));
        fields.insert("ingested_at".to_owned(), Json::Text(self.ingested_at));
        if let Some(size) = self.file_size {
            fields.insert("file_size".to_owned(), Json::Number(Number::from(size)));
        }
        if let Some(content_type) = self.content_type {
            fields.insert("content_type".to_owned(), Json::Text(content_type));
        }
        Json::Object(fields)
    }
}

fn optional_text(value: Option<String>) -> Json {
    match value {
        Some(text) => Json::Text(text),
        None => Json::Null,
    }
}

// _build_file_metadata_entry (endpoints.py:205-254) with the response already narrowed to its two fields
#[must_use]
pub fn build_file_metadata_entry(
    file_id: Option<&str>,
    file: Option<&UploadedFileInfo>,
    file_url: Option<&str>,
    now: DateTime<Utc>,
) -> FileMetadataEntry {
    FileMetadataEntry {
        file_id: file_id.map(str::to_owned),
        filename: file.map(|uploaded| uploaded.filename.clone()),
        file_url: file_url.map(str::to_owned),
        ingested_at: isoformat(now),
        file_size: file.map(|uploaded| uploaded.size),
        content_type: file.map(|uploaded| uploaded.content_type.clone()),
    }
}

// datetime.isoformat() for an aware UTC datetime: the fraction only when the microsecond is not zero
#[must_use]
pub fn isoformat(at: DateTime<Utc>) -> String {
    if at.timestamp_subsec_micros() == 0 {
        at.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    } else {
        at.format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()
    }
}
