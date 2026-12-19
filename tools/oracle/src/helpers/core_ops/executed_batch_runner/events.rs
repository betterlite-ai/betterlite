use betterlite_core::api::executed_batch_runner::ports::RouterMethod;
use betterlite_db::managed_resource_rows::files::ManagedObjectPurpose;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::batches::records::BatchObject;
use serde::{Deserialize, Serialize};

// One record per dependency call the runner makes, in the order it makes them
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(super) enum Event {
    Download {
        storage_url: String,
    },
    LoadBatch {
        batch_id: String,
    },
    LoadStatus {
        batch_id: String,
    },
    CompareAndSet {
        unchanged: UnchangedEvent,
        updated_by: Option<String>,
        batch: Box<BatchObject>,
    },
    UnifiedBatchId {
        batch_id: String,
        model_id: String,
    },
    LoadFile {
        file_id: String,
    },
    Store {
        unified_object_id: String,
        model_object_id: String,
        file_purpose: ManagedObjectPurpose,
        request_tags: Option<Vec<String>>,
        user_id: Option<String>,
    },
    ModelIds {
        model_name: String,
    },
    Router {
        method: RouterMethod,
        params: JsonObject,
    },
    Upload {
        filename: String,
        target_storage: String,
        target_model_names: Vec<String>,
        lines: Vec<UploadedLine>,
        user_id: Option<String>,
    },
}

// the comparison a compare-and-set carries: the status it requires and, for a takeover, the last beat
#[derive(Debug, Clone, Serialize)]
pub(super) struct UnchangedEvent {
    pub(super) status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) updated_at: Option<UpdatedBefore>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct UpdatedBefore {
    pub(super) lt: String,
}

// one JSONL line of an uploaded result file, read back so the minted ids can be masked
#[derive(Debug, Clone, Deserialize, Serialize)]
pub(super) struct UploadedLine {
    pub(super) id: String,
    pub(super) custom_id: String,
    pub(super) response: Option<UploadedResponse>,
    pub(super) error: Option<Json>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub(super) struct UploadedResponse {
    pub(super) status_code: i64,
    pub(super) request_id: String,
    pub(super) body: JsonObject,
}
