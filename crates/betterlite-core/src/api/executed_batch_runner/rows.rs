use std::slice::from_ref;
use std::str::FromStr;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::files::records::FilesPurpose;
use rust_decimal::Decimal;

use crate::api::executed_batch_input::row::{ResultRow, result_line};
use crate::api::file_storage_contracts::storage::LITELLM_DB_BACKEND_NAME;
use crate::api::request_principal_metadata::principal::{UserKeyLogMetadata, logged_api_key};

use super::BatchRun;
use super::error::RunnerError;
use super::ports::{
    BatchStore, InputFileStorage, ManagedBatchFiles, ResultFileUploader, ResultUpload,
};
use super::runner::ExecutedBatchRunner;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ResultKind {
    Output,
    Error,
}

impl ResultKind {
    // the file name suffix _upload_results builds
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::Output => "output",
            Self::Error => "error",
        }
    }
}

// _row_metadata: the key's sanitized logging facts plus the key, the budget, the tags and the batch id
pub(super) fn row_metadata(run: &BatchRun) -> Result<JsonObject, serde_json::Error> {
    let logged = UserKeyLogMetadata::from(&run.principal);
    let encoded = serde_json::to_string(&logged)?;
    let mut metadata: JsonObject = serde_json::from_str(&encoded)?;
    metadata.insert(
        "user_api_key".to_owned(),
        text_or_null(logged_api_key(&run.principal)),
    );
    metadata.insert(
        "user_api_end_user_max_budget".to_owned(),
        budget_number(run.principal.end_user_max_budget)?,
    );
    metadata.insert(
        "tags".to_owned(),
        Json::List(run.request_tags.iter().cloned().map(Json::Text).collect()),
    );
    metadata.insert(
        "batch_id".to_owned(),
        Json::Text(run.unified_batch_id.clone()),
    );
    Ok(metadata)
}

pub(super) fn text_or_null(value: Option<&str>) -> Json {
    match value {
        Some(text) => Json::Text(text.to_owned()),
        None => Json::Null,
    }
}

// UserAPIKeyAuth declares end_user_max_budget as a float, and a float prints a whole amount as 4.0
pub(super) fn budget_number(amount: Option<Decimal>) -> Result<Json, serde_json::Error> {
    let Some(mut float) = amount else {
        return Ok(Json::Null);
    };
    if float.scale() == 0 {
        float.rescale(1);
    }
    Ok(Json::Number(serde_json::Number::from_str(
        &float.to_string(),
    )?))
}

impl<Store, Files, Storage, Uploader> ExecutedBatchRunner<'_, Store, Files, Storage, Uploader>
where
    Store: BatchStore,
    Files: ManagedBatchFiles,
    Storage: InputFileStorage,
    Uploader: ResultFileUploader,
{
    // _upload_results: one JSONL line per outcome in input order, skipped for an empty side
    pub(super) async fn upload_results(
        &self,
        run: &BatchRun,
        kind: ResultKind,
        rows: &[&ResultRow],
    ) -> Result<Option<String>, RunnerError<Store, Files, Storage, Uploader>> {
        if rows.is_empty() {
            return Ok(None);
        }
        let mut content = String::new();
        for row in rows.iter().copied() {
            let line = result_line(row);
            let encoded = serde_json::to_string(&line).map_err(|source| RunnerError::<
                Store,
                Files,
                Storage,
                Uploader,
            >::Encode {
                source,
            })?;
            content.push_str(&encoded);
            content.push('\n');
        }
        let filename = format!("{}_{}.jsonl", run.llm_batch_id, kind.name());
        let upload = ResultUpload {
            filename: &filename,
            content: content.as_bytes(),
            content_type: "application/jsonl",
            target_storage: LITELLM_DB_BACKEND_NAME,
            target_model_names: from_ref(&run.model),
            purpose: FilesPurpose::BatchOutput,
            principal: &run.principal,
        };
        let file_id = self
            .deps
            .uploader
            .upload(upload)
            .await
            .map_err(RunnerError::<Store, Files, Storage, Uploader>::Upload)?;
        Ok(Some(file_id))
    }
}
