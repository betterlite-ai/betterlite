use betterlite_models::decisions::Json;
use indexmap::IndexMap;

// The resolved second-request target: the URL and the initial body the transform may read
pub(super) struct UploadTarget {
    pub(super) url: String,
    pub(super) data: Option<IndexMap<String, Json>>,
}
