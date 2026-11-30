use betterlite_oracle_helper_api::error::{HelperError, OrHelperError as _};
use betterlite_oracle_helper_api::helper::{Helper, HelperResult};
use betterlite_server::rag_ingest_store::entry::{UploadedFileInfo, build_file_metadata_entry};
use chrono::{DateTime, Utc};
use serde::Deserialize;

mod tests;

// a fixed instant with microseconds, so both sides build a timestamp with a fraction and the case strips it
const INGEST_INSTANT: &str = "2026-04-01T12:26:40.123456+00:00";

// the response file_id, the uploaded file and the url _build_file_metadata_entry reads
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    #[serde(default)]
    pub(crate) file_id: Option<serde_json::Value>,
    #[serde(default)]
    pub(crate) file: Option<FileInput>,
    #[serde(default)]
    pub(crate) file_url: Option<String>,
}

// the file_data tuple: the content is size bytes of filler, since only its length reaches the entry
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FileInput {
    pub(crate) filename: String,
    pub(crate) size: u64,
    pub(crate) content_type: String,
}

pub(crate) struct Op;

impl Helper for Op {
    type Input = Input;

    fn run(input: &Self::Input) -> HelperResult {
        let file = input.file.as_ref().map(|uploaded| UploadedFileInfo {
            filename: uploaded.filename.clone(),
            size: uploaded.size,
            content_type: uploaded.content_type.clone(),
        });
        let file_id = match input.file_id.as_ref() {
            Some(serde_json::Value::String(text)) => Some(text.as_str()),
            Some(
                serde_json::Value::Null
                | serde_json::Value::Bool(_)
                | serde_json::Value::Number(_)
                | serde_json::Value::Array(_)
                | serde_json::Value::Object(_),
            )
            | None => None,
        };
        let now = DateTime::parse_from_rfc3339(INGEST_INSTANT)
            .map(|moment| moment.with_timezone(&Utc))
            .or_value_error()?;
        let entry =
            build_file_metadata_entry(file_id, file.as_ref(), input.file_url.as_deref(), now);
        let mut value = serde_json::to_value(&entry)?;
        let fields = value
            .as_object_mut()
            .ok_or("the file metadata entry serializes as an object")
            .or_value_error()?;
        let ingested_at = fields
            .get("ingested_at")
            .and_then(serde_json::Value::as_str)
            .ok_or("the file metadata entry carries its ingested_at")
            .or_value_error()?
            .to_owned();
        check_isoformat(&ingested_at)?;
        fields.remove("ingested_at");
        Ok(value)
    }
}

// the two sides read different clocks, so the case compares everything but a timestamp Python can parse
fn check_isoformat(text: &str) -> Result<(), Box<HelperError>> {
    DateTime::parse_from_rfc3339(text)
        .ok()
        .filter(|moment| moment.offset().local_minus_utc() == 0_i32)
        .ok_or("ingested_at is a UTC isoformat timestamp")
        .or_value_error()
        .map(drop)
}
