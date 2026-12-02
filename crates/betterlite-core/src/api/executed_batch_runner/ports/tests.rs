use betterlite_openai::batches::records::{
    BatchObject, BatchObjectKind, BatchStatus, RequestCounts,
};
use serde_json::Map;

use super::stored_batch;

#[test]
fn stored_batch_preserves_the_typed_row() {
    let batch = BatchObject {
        id: "litellm_batch_1".to_owned(),
        completion_window: "24h".to_owned(),
        created_at: 10,
        endpoint: "/v1/chat/completions".to_owned(),
        input_file_id: "file-input".to_owned(),
        object: BatchObjectKind::Batch,
        status: BatchStatus::InProgress,
        cancelled_at: None,
        cancelling_at: None,
        completed_at: None,
        error_file_id: None,
        errors: None,
        expired_at: None,
        expires_at: Some(20),
        failed_at: None,
        finalizing_at: None,
        in_progress_at: Some(10),
        metadata: None,
        model: Some("gpt-4o".to_owned()),
        output_file_id: None,
        request_counts: Some(RequestCounts {
            completed: 0,
            failed: 0,
            total: 1,
        }),
        usage: None,
        provider_fields: Map::new(),
    };

    let write = stored_batch(&batch).unwrap();

    assert_eq!(write.id, batch.id);
    assert_eq!(write.status, "in_progress");
    assert_eq!(
        serde_json::from_str::<BatchObject>(&write.file_object).unwrap(),
        batch
    );
}
