use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchObject;

use crate::api::request_model_overrides::diagnostics::DiagnosticLevel;

use super::input::StoredBatchRow;

// One batch-route answer: tags, the request's metadata mapping, the stored row pair, or the provider's created batch
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchRouteSupportResult {
    RequestTags { tags: Option<Vec<String>> },
    LitellmMetadataOf { data: JsonObject },
    BatchFromDatabase(BatchFromDatabaseAnswer),
    InputFileNeedNotBeManaged,
    OpenaiFallback,
    ResolvedInputFileStorageUrl(ResolvedInputFileStorageUrl),
    CreatedProviderBatch(CreatedProviderBatch),
}

// _batch_from_database answers with the row and batch it was given, failed or untouched
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchFromDatabaseAnswer {
    pub row: Option<StoredBatchRow>,
    pub batch: Option<BatchObject>,
}

// one record per diagnostic LiteLLM logs, in the order it logs them; the caller decides where they go
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteDiagnostic {
    pub level: DiagnosticLevel,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedInputFileStorageUrl {
    pub url: Option<String>,
    pub diagnostics: Vec<RouteDiagnostic>,
}

// the router's batch with the ids this module owns set on the answer
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedProviderBatch {
    pub batch: BatchObject,
    pub unified_file_id: String,
    pub diagnostics: Vec<RouteDiagnostic>,
}
