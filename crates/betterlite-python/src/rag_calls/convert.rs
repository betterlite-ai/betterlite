use betterlite_config::credentials::CredentialValues;
use betterlite_core::rag::ingestion::config::IngestionOptions;
use betterlite_core::rag::ingestion::upload::FileData;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::api::speech_chat_bridge::audio_base64::{
    SpeechAudioError, decode_chat_audio_base64,
};
use betterlite_rag::rag_ingest_entry::entry::FileObject;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use secrecy::SecretString;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
mod tests;
// The two entries litellm.rag holds: aingest builds one session, aquery another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Entry {
    Ingest,
    Query,
}
// One native session's settings: the entry it serves and, per entry, the wheel sessions it borrows.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SessionWire {
    pub(crate) entry: Entry,
    // the completion session wire, its call settings and the other families' session wires
    #[serde(default)]
    pub(crate) completion_session: Option<JsonObject>,
    #[serde(default)]
    pub(crate) completion_settings: Option<JsonObject>,
    #[serde(default)]
    pub(crate) vector_store: Option<JsonObject>,
    #[serde(default)]
    pub(crate) rerank: Option<JsonObject>,
    #[serde(default)]
    pub(crate) cost: Option<JsonObject>,
    #[serde(default)]
    pub(crate) credentials: Vec<CredentialWire>,
    #[serde(default)]
    pub(crate) embedding: EmbeddingSettingsWire,
}
// one litellm.credential_list entry: the name a caller asks for and the values it resolves to
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CredentialWire {
    pub(crate) credential_name: String,
    pub(crate) credential_values: CredentialValues,
}
// The embedding settings the ingest session sends: litellm.api_base, api_key, openai_key and drop_params.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct EmbeddingSettingsWire {
    pub(crate) api_base: Option<String>,
    pub(crate) api_key: Option<SecretString>,
    pub(crate) openai_key: Option<SecretString>,
    pub(crate) drop_params: Option<bool>,
}
// litellm.aingest's arguments, every source optional
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IngestWire {
    pub(crate) ingest_options: IngestionOptions,
    #[serde(default)]
    pub(crate) file_data: Option<FileDataWire>,
    #[serde(default)]
    pub(crate) file: Option<FileObject>,
    #[serde(default)]
    pub(crate) file_url: Option<String>,
    #[serde(default)]
    pub(crate) file_id: Option<String>,
}
// The (filename, content, content_type) tuple as JSON: the bytes cross base64-encoded.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileDataWire {
    pub(crate) filename: String,
    pub(crate) content: String,
    pub(crate) content_type: String,
}
impl FileDataWire {
    pub(crate) fn resolve(self) -> Result<FileData, SpeechAudioError> {
        Ok(FileData {
            filename: self.filename,
            content: decode_chat_audio_base64(&self.content)?,
            content_type: self.content_type,
        })
    }
}
// litellm.aquery's arguments: the retrieval config and the completion call's leftover fields
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct QueryWire {
    pub(crate) model: String,
    pub(crate) messages: Json,
    pub(crate) retrieval_config: JsonObject,
    #[serde(default)]
    pub(crate) rerank: Option<JsonObject>,
    #[serde(default)]
    pub(crate) stream: bool,
    #[serde(default)]
    pub(crate) vector_store_params: Option<JsonObject>,
    #[serde(default)]
    pub(crate) extras: JsonObject,
}
// What a query answers: the settled model response or the chunks a stream delivers.
#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum QueryAnswerWire {
    Response { body: Json },
    Stream { chunks: Vec<String> },
}
// The JSON text NativeRagError carries: LiteLLM's exception name and the fields its class keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct NativeRagErrorPayload {
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) message: String,
    pub(crate) status_code: Option<u16>,
    pub(crate) llm_provider: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) body: Option<Json>,
    pub(crate) headers: BTreeMap<String, String>,
    pub(crate) num_retries: Option<i64>,
    pub(crate) max_retries: Option<i64>,
}
impl NativeRagErrorPayload {
    #[cfg_attr(test, mutants::skip)]
    #[must_use]
    pub(crate) fn from_class(class: &ErrorClass) -> Self {
        let metadata = class.metadata();
        let mut headers = BTreeMap::new();
        if let ErrorClass::RateLimit(details) = class {
            headers.clone_from(&details.headers);
        }
        Self {
            kind: class_name(class).to_owned(),
            message: class_message(class),
            // a plain Exception carries no status_code; every LiteLLM error class does
            status_code: class_status(class),
            llm_provider: metadata.provider,
            model: metadata.model,
            body: None,
            headers,
            num_retries: metadata.retry.num_retries.map(i64::from),
            max_retries: metadata.retry.max_retries.map(i64::from),
        }
    }
}
