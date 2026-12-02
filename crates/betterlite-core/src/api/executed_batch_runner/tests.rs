#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_db::auxiliary_repository::batch::{BatchUnchanged, ManagedBatchRepository};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_db::managed_resource_rows::files::ManagedObjectPurpose;
use betterlite_models::decisions::Json;
use betterlite_openai::batches::records::{
    BatchEndpoint as StoredEndpoint, BatchStatus, RequestCounts,
};
use betterlite_openai::files::records::FilesPurpose;
use betterlite_redis::config_sync::publish::PublishChange;
use chrono::DateTime;
use indexmap::IndexMap;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::api::executed_batch_input::parse::BatchEndpoint as InputEndpoint;
use crate::api::executed_batch_input::row::{EXPIRED_MESSAGE, RowFailure, proxy_exception_status};
use crate::api::executed_batch_input::transition::BatchStatus as TransitionStatus;
use crate::api::executed_batch_runner::error::RunnerError;
use crate::api::executed_batch_runner::ports::{
    BatchStore, RandomIds, RouterMethod, RunnerClock, SystemClock,
};
use crate::api::executed_batch_runner::records::{
    BatchUpdate, apply_update, endpoint_name, set_status_at, status_name,
};
use crate::api::executed_batch_runner::{
    CancelExecutedBatch, ExecutedBatchRunnerInput, ExecutedBatchRunnerResult,
    ExecutedBatchRunnerSettings, FailAbandonedExecutedBatch, RUNNER_LOST_MESSAGE,
};
use crate::api::request_principal_metadata::PrincipalFacts;

mod support;

use self::support::{
    Harness, RouterAnswer, ScriptedClock, ScriptedRouter, ScriptedStorage, ScriptedUploader,
    StorageAnswer, answer_body, batch_object, body_answer, create_input, input_lines, settings,
    uploaded_lines,
};

#[tokio::test]
async fn executed_batch_success() {
    let harness = Harness::new();
    let input =
        ExecutedBatchRunnerInput::Create(create_input("gpt-4o", Some(vec!["tag-a".to_owned()])));
    let result = harness.runner().execute(&input).await.unwrap();
    let ExecutedBatchRunnerResult::Created(created) = result else {
        panic!("create answers with the created batch");
    };
    assert_eq!(created.batch.id, "litellm_batch_unified");
    assert_eq!(created.batch.status, BatchStatus::Validating);
    assert_eq!(created.batch.endpoint, "/v1/chat/completions");
    assert_eq!(created.batch.completion_window, "24h");
    assert_eq!(created.batch.input_file_id, "file-input");
    assert_eq!(created.batch.created_at, 1000);
    assert_eq!(created.batch.expires_at, Some(87_400));
    assert_eq!(created.batch.model.as_deref(), Some("gpt-4o"));
    assert_eq!(
        created.batch.metadata,
        Some(IndexMap::from([("trace".to_owned(), "t1".to_owned())]))
    );
    assert_eq!(
        created.batch.request_counts,
        Some(RequestCounts {
            completed: 0,
            failed: 0,
            total: 2,
        })
    );
    assert_eq!(created.run.llm_batch_id, "litellm_batch_abc123");
    assert_eq!(created.run.deadline, 87_400.0);

    let stored = harness.files.stored();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].unified_object_id, "litellm_batch_unified");
    assert_eq!(stored[0].model_object_id, "deployment-1");
    assert_eq!(stored[0].purpose, ManagedObjectPurpose::Batch);
    assert_eq!(stored[0].request_tags, Some(vec!["tag-a".to_owned()]));
    assert_eq!(stored[0].batch.status, BatchStatus::Validating);
    assert_eq!(stored[0].user_id, None);
    assert!(stored[0].persist_attribution);
    assert!(stored[0].batch_processed);
    assert_eq!(harness.files.file_queries(), vec!["file-input".to_owned()]);
    assert_eq!(harness.store.cas_calls()[0].updated_by, None);
    assert_eq!(
        harness.storage.calls(),
        vec![(
            "litellm_db".to_owned(),
            "s3://bucket/input.jsonl".to_owned()
        )]
    );

    let final_batch = harness.store.batch().unwrap();
    assert_eq!(final_batch.status, BatchStatus::Completed);
    assert_eq!(final_batch.in_progress_at, Some(1000));
    assert_eq!(final_batch.finalizing_at, Some(1000));
    assert_eq!(final_batch.completed_at, Some(1000));
    assert_eq!(final_batch.cancelled_at, None);
    assert_eq!(
        final_batch.request_counts,
        Some(RequestCounts {
            completed: 2,
            failed: 0,
            total: 2,
        })
    );
    assert_eq!(final_batch.output_file_id.as_deref(), Some("file-output"));
    assert_eq!(final_batch.error_file_id, None);
    assert_eq!(harness.store.status_loads(), 1);

    let uploads = harness.uploader.uploads();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].filename, "litellm_batch_abc123_output.jsonl");
    assert_eq!(uploads[0].content_type, "application/jsonl");
    assert_eq!(uploads[0].target_storage, "litellm_db");
    assert_eq!(uploads[0].target_model_names, vec!["gpt-4o".to_owned()]);
    assert_eq!(uploads[0].purpose, FilesPurpose::BatchOutput);
    assert_eq!(uploads[0].user_id, None);
    assert!(uploads[0].content.ends_with('\n'));
    let lines = uploaded_lines(&uploads[0]);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0].custom_id, "req-1");
    assert_eq!(lines[1].custom_id, "req-2");
    let first = lines[0].response.as_ref().unwrap();
    assert_eq!(first.status_code, 200);
    assert!(first.request_id.starts_with("req_"));
    assert!(lines[0].id.starts_with("batch_req_"));
    assert!(lines[0].error.is_none());

    let calls = harness.router.calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].method, RouterMethod::Completion);
    assert_eq!(
        calls[0].params.get("model"),
        Some(&Json::Text("gpt-4o".to_owned()))
    );
    assert_eq!(
        calls[0].params.get("disable_fallbacks"),
        Some(&Json::Bool(true))
    );
    let Json::Object(metadata) = calls[0].params.get("metadata").unwrap() else {
        panic!("the row metadata is an object");
    };
    assert_eq!(
        metadata.get("batch_id"),
        Some(&Json::Text("litellm_batch_unified".to_owned()))
    );
    assert_eq!(
        metadata.get("tags"),
        Some(&Json::List(vec![Json::Text("tag-a".to_owned())]))
    );
    assert_eq!(metadata.get("user_api_key"), Some(&Json::Null));

    let metrics = harness.metrics.calls();
    assert_eq!(metrics.len(), 1);
    assert_eq!(
        metrics[0],
        (
            "gpt-4o".to_owned(),
            "openai".to_owned(),
            String::new(),
            String::new(),
            String::new()
        )
    );
}

#[tokio::test]
async fn partial_row_failure() {
    let harness = Harness::new();
    harness.router.set_answers(vec![
        body_answer("chatcmpl-1"),
        RouterAnswer::Failure(RowFailure {
            status_code: Some(429),
            error_type: "RateLimitError".to_owned(),
            message: "slow down".to_owned(),
        }),
    ]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();

    let final_batch = harness.store.batch().unwrap();
    assert_eq!(final_batch.status, BatchStatus::Completed);
    assert_eq!(
        final_batch.request_counts,
        Some(RequestCounts {
            completed: 1,
            failed: 1,
            total: 2,
        })
    );
    assert_eq!(final_batch.output_file_id.as_deref(), Some("file-output"));
    assert_eq!(final_batch.error_file_id.as_deref(), Some("file-error"));

    let uploads = harness.uploader.uploads();
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[0].filename, "litellm_batch_abc123_output.jsonl");
    assert_eq!(uploads[1].filename, "litellm_batch_abc123_error.jsonl");
    let succeeded = uploaded_lines(&uploads[0]);
    assert_eq!(succeeded.len(), 1);
    assert_eq!(succeeded[0].custom_id, "req-1");
    let failed = uploaded_lines(&uploads[1]);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].custom_id, "req-2");
    let response = failed[0].response.as_ref().unwrap();
    assert_eq!(response.status_code, 429);
    let Json::Object(error) = response.body.get("error").unwrap() else {
        panic!("the failed row keeps an error body");
    };
    assert_eq!(
        error.get("type"),
        Some(&Json::Text("RateLimitError".to_owned()))
    );
    assert_eq!(
        error.get("message"),
        Some(&Json::Text("slow down".to_owned()))
    );
    assert_eq!(error.get("param"), Some(&Json::Null));
    assert_eq!(error.get("code"), Some(&Json::Null));
    assert!(failed[0].error.is_none());
}

#[tokio::test]
async fn batch_cancel_race() {
    let mut harness = Harness::new();
    harness.clock = ScriptedClock::new(vec![1000.0], vec![0.0, 2.0]);
    harness
        .store
        .script_statuses(&["in_progress", "cancelling"]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();

    let final_batch = harness.store.batch().unwrap();
    assert_eq!(final_batch.status, BatchStatus::Cancelled);
    assert_eq!(final_batch.cancelled_at, Some(1000));
    assert_eq!(final_batch.cancelling_at, Some(1000));
    assert_eq!(
        final_batch.request_counts,
        Some(RequestCounts {
            completed: 1,
            failed: 0,
            total: 2,
        })
    );
    assert_eq!(final_batch.output_file_id.as_deref(), Some("file-output"));
    assert_eq!(final_batch.error_file_id, None);
    assert_eq!(harness.store.status_loads(), 2);
    assert_eq!(harness.router.calls().len(), 1);
    let uploads = harness.uploader.uploads();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].filename, "litellm_batch_abc123_output.jsonl");
    assert_eq!(uploaded_lines(&uploads[0]).len(), 1);
}

#[tokio::test]
async fn concurrency_is_bounded() {
    let mut harness = Harness::new();
    harness.settings = settings(1, 86_400);
    harness.storage =
        ScriptedStorage::new(StorageAnswer::Content(input_lines(&["req-1", "req-2"])));
    harness.router.set_answers(vec![
        RouterAnswer::AfterBody {
            seconds: 1,
            body: serde_json::to_string(&answer_body("chatcmpl-1")).unwrap(),
        },
        RouterAnswer::AfterBody {
            seconds: 1,
            body: serde_json::to_string(&answer_body("chatcmpl-2")).unwrap(),
        },
    ]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));

    harness.runner().execute(&input).await.unwrap();

    assert_eq!(harness.router.max_active(), 1);
}

#[tokio::test]
async fn stale_runner_failed() {
    let harness = Harness::new();
    let stale = batch_object("litellm_batch_unified", BatchStatus::InProgress);
    harness.store.set_batch(Some(stale.clone()));
    let input = ExecutedBatchRunnerInput::FailAbandoned(FailAbandonedExecutedBatch {
        batch: stale,
        principal: PrincipalFacts::default(),
    });
    let result = harness.runner().execute(&input).await.unwrap();
    let ExecutedBatchRunnerResult::Failed(failed) = result else {
        panic!("an abandoned batch answers with the failed row");
    };
    assert_eq!(failed.id, "litellm_batch_unified");
    assert_eq!(failed.status, BatchStatus::Failed);
    assert_eq!(failed.failed_at, Some(1000));
    let errors = failed.errors.as_ref().unwrap();
    assert_eq!(errors.object.as_deref(), Some("list"));
    let error = &errors.data.as_ref().unwrap()[0];
    assert_eq!(error.code.as_deref(), Some("runner_lost"));
    assert_eq!(error.message.as_deref(), Some(RUNNER_LOST_MESSAGE));
    assert_eq!(harness.store.batch().unwrap().status, BatchStatus::Failed);
    let calls = harness.store.cas_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].unchanged_status.as_deref(), Some("in_progress"));
    assert_eq!(
        calls[0].unchanged_updated_before,
        Some(DateTime::from_timestamp(999_820, 0).unwrap())
    );
}

#[tokio::test]
async fn managed_repository_adapter_forwards_store_operations() {
    let publish: PublishChange<TableError> = Arc::new(|_| Box::pin(async { Ok(()) }));
    let repository = ManagedBatchRepository::new(None, publish);
    let batch = batch_object("litellm_batch_adapter", BatchStatus::InProgress);

    assert!(
        BatchStore::load_batch(&repository, &batch.id)
            .await
            .is_err()
    );
    assert!(
        BatchStore::load_status(&repository, &batch.id)
            .await
            .is_err()
    );
    assert!(
        BatchStore::compare_and_set(&repository, &batch, &BatchUnchanged::default(), None)
            .await
            .is_err()
    );
    assert!(
        BatchStore::touch(&repository, &batch.id, None)
            .await
            .is_err()
    );
}

#[test]
fn stored_batch_preserves_the_typed_row() {
    let batch = batch_object("litellm_batch_1", BatchStatus::InProgress);
    let write = super::ports::stored_batch(&batch).unwrap();
    assert_eq!(write.id, batch.id);
    assert_eq!(write.status, "in_progress");
    assert_eq!(
        serde_json::from_str::<betterlite_openai::batches::records::BatchObject>(
            &write.file_object
        )
        .unwrap(),
        batch
    );
}

#[test]
fn result_kinds_name_the_published_files() {
    assert_eq!(super::rows::ResultKind::Output.name(), "output");
    assert_eq!(super::rows::ResultKind::Error.name(), "error");
}

#[test]
fn metadata_budget_preserves_float_precision_and_optional_key() {
    assert_eq!(super::rows::budget_number(None).unwrap(), Json::Null);
    assert_eq!(
        super::rows::budget_number(Some(Decimal::new(4, 0))).unwrap(),
        Json::Number(serde_json::Number::from_f64(4.0).unwrap())
    );
    assert_eq!(
        super::rows::budget_number(Some(Decimal::new(425, 2))).unwrap(),
        Json::Number(serde_json::Number::from_f64(4.25).unwrap())
    );
    assert_eq!(super::rows::text_or_null(None), Json::Null);
    assert_eq!(
        super::rows::text_or_null(Some("key")),
        Json::Text("key".to_owned())
    );
}

#[test]
fn status_names_and_endpoint_paths_cover_stored_values() {
    assert_eq!(status_name(BatchStatus::Validating), "validating");
    assert_eq!(status_name(BatchStatus::Failed), "failed");
    assert_eq!(status_name(BatchStatus::InProgress), "in_progress");
    assert_eq!(status_name(BatchStatus::Finalizing), "finalizing");
    assert_eq!(status_name(BatchStatus::Completed), "completed");
    assert_eq!(status_name(BatchStatus::Expired), "expired");
    assert_eq!(status_name(BatchStatus::Cancelling), "cancelling");
    assert_eq!(status_name(BatchStatus::Cancelled), "cancelled");
    assert_eq!(
        endpoint_name(StoredEndpoint::ChatCompletions),
        Some("/v1/chat/completions")
    );
    assert_eq!(
        endpoint_name(StoredEndpoint::Embeddings),
        Some("/v1/embeddings")
    );
    assert_eq!(
        endpoint_name(StoredEndpoint::Completions),
        Some("/v1/completions")
    );
    assert_eq!(
        endpoint_name(StoredEndpoint::Responses),
        Some("/v1/responses")
    );
    assert_eq!(endpoint_name(StoredEndpoint::Ocr), Some("/v1/ocr"));
    assert_eq!(
        endpoint_name(StoredEndpoint::ImageGenerations),
        Some("/v1/images/generations")
    );
    assert_eq!(
        endpoint_name(StoredEndpoint::ImageEdits),
        Some("/v1/images/edits")
    );
    assert_eq!(
        endpoint_name(StoredEndpoint::VideoGenerations),
        Some("/v1/videos/generations")
    );
    assert_eq!(endpoint_name(StoredEndpoint::Videos), Some("/v1/videos"));
    assert_eq!(
        endpoint_name(StoredEndpoint::VideoEdits),
        Some("/v1/videos/edits")
    );
    assert_eq!(
        endpoint_name(StoredEndpoint::VideoExtensions),
        Some("/v1/videos/extensions")
    );
}

#[test]
fn endpoint_router_methods_and_status_conversion_cover_all_supported_values() {
    assert_eq!(
        RouterMethod::for_endpoint(InputEndpoint::ChatCompletions),
        RouterMethod::Completion
    );
    assert_eq!(
        RouterMethod::for_endpoint(InputEndpoint::Completions),
        RouterMethod::TextCompletion
    );
    assert_eq!(
        RouterMethod::for_endpoint(InputEndpoint::Embeddings),
        RouterMethod::Embedding
    );
    assert_eq!(
        RouterMethod::for_endpoint(InputEndpoint::Responses),
        RouterMethod::Responses
    );
    assert_eq!(
        BatchStatus::from(TransitionStatus::InProgress),
        BatchStatus::InProgress
    );
    assert_eq!(
        BatchStatus::from(TransitionStatus::Finalizing),
        BatchStatus::Finalizing
    );
    assert_eq!(
        BatchStatus::from(TransitionStatus::Completed),
        BatchStatus::Completed
    );
    assert_eq!(
        BatchStatus::from(TransitionStatus::Failed),
        BatchStatus::Failed
    );
    assert_eq!(
        BatchStatus::from(TransitionStatus::Cancelling),
        BatchStatus::Cancelling
    );
    assert_eq!(
        BatchStatus::from(TransitionStatus::Cancelled),
        BatchStatus::Cancelled
    );
    assert_eq!(
        BatchStatus::from(TransitionStatus::Expired),
        BatchStatus::Expired
    );
}

#[test]
fn system_clock_and_random_ids_supply_live_values() {
    let clock = SystemClock::new();
    let wall = clock.wall_time();
    assert!(wall.whole_seconds > 1_700_000_000);
    assert!(clock.utc_now().timestamp() > 1_700_000_000);
    std::thread::sleep(Duration::from_millis(5));
    let monotonic = clock.monotonic_seconds();
    assert!(monotonic > 0.0);
    assert!(monotonic < 1.0);
    let id = RandomIds.next_hex();
    assert_eq!(id.len(), 32);
    assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
}

#[rstest]
#[case::in_progress(TransitionStatus::InProgress)]
#[case::finalizing(TransitionStatus::Finalizing)]
#[case::completed(TransitionStatus::Completed)]
#[case::failed(TransitionStatus::Failed)]
#[case::cancelling(TransitionStatus::Cancelling)]
#[case::cancelled(TransitionStatus::Cancelled)]
#[case::expired(TransitionStatus::Expired)]
fn updates_status_timestamps_and_optional_fields(#[case] status: TransitionStatus) {
    let mut batch = batch_object("litellm_batch_update", BatchStatus::InProgress);
    set_status_at(&mut batch, status, 123);
    let timestamp = match status {
        TransitionStatus::InProgress => batch.in_progress_at,
        TransitionStatus::Finalizing => batch.finalizing_at,
        TransitionStatus::Completed => batch.completed_at,
        TransitionStatus::Failed => batch.failed_at,
        TransitionStatus::Cancelling => batch.cancelling_at,
        TransitionStatus::Cancelled => batch.cancelled_at,
        TransitionStatus::Expired => batch.expired_at,
    };
    assert_eq!(timestamp, Some(123));
}

#[test]
fn updates_optional_batch_fields() {
    let mut batch = batch_object("litellm_batch_update", BatchStatus::InProgress);
    let update = BatchUpdate {
        errors: Some(crate::api::executed_batch_runner::records::failure_errors(
            "internal_error",
            "failure",
        )),
        output_file_id: Some(Some("output".to_owned())),
        error_file_id: Some(None),
        request_counts: Some(RequestCounts {
            completed: 1,
            failed: 2,
            total: 3,
        }),
    };
    apply_update(&mut batch, &update);
    assert_eq!(batch.output_file_id.as_deref(), Some("output"));
    assert_eq!(batch.error_file_id, None);
    assert_eq!(batch.request_counts.unwrap().failed, 2);
    assert_eq!(
        batch.errors.unwrap().data.unwrap()[0].code.as_deref(),
        Some("internal_error")
    );
}

#[tokio::test]
async fn stale_runner_falls_back_to_the_loaded_row() {
    let harness = Harness::new();
    let stale = batch_object("litellm_batch_unified", BatchStatus::InProgress);
    harness.store.set_batch(Some(stale.clone()));
    harness.store.script_cas(&[false]);
    let input = ExecutedBatchRunnerInput::FailAbandoned(FailAbandonedExecutedBatch {
        batch: stale,
        principal: PrincipalFacts::default(),
    });
    let result = harness.runner().execute(&input).await.unwrap();
    let ExecutedBatchRunnerResult::Failed(failed) = result else {
        panic!("a lost take-over answers with the loaded row");
    };
    assert_eq!(failed.status, BatchStatus::InProgress);
    assert_eq!(
        harness.store.batch().unwrap().status,
        BatchStatus::InProgress
    );
}

#[tokio::test]
async fn completion_window_expired() {
    let mut harness = Harness::new();
    harness.settings = settings(1, 0);
    harness.storage = ScriptedStorage::new(StorageAnswer::Content(input_lines(&["req-1"])));
    harness.uploader = ScriptedUploader::new(vec![Ok("file-error".to_owned())]);
    harness.router.set_answers(Vec::new());
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();

    let final_batch = harness.store.batch().unwrap();
    assert_eq!(final_batch.status, BatchStatus::Expired);
    assert_eq!(final_batch.expired_at, Some(1000));
    assert_eq!(
        final_batch.request_counts,
        Some(RequestCounts {
            completed: 0,
            failed: 1,
            total: 1,
        })
    );
    assert_eq!(final_batch.output_file_id, None);
    assert_eq!(final_batch.error_file_id.as_deref(), Some("file-error"));
    assert!(harness.router.calls().is_empty());
    let uploads = harness.uploader.uploads();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].filename, "litellm_batch_abc123_error.jsonl");
    let lines = uploaded_lines(&uploads[0]);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].custom_id, "req-1");
    assert!(lines[0].response.is_none());
    let error = lines[0].error.as_ref().unwrap();
    assert_eq!(error.code, "batch_expired");
    assert_eq!(error.message, EXPIRED_MESSAGE);
}

#[tokio::test]
async fn result_files_published() {
    let mut harness = Harness::new();
    harness.settings = settings(1, 1);
    harness.storage = ScriptedStorage::new(StorageAnswer::Content(input_lines(&[
        "req-1", "req-2", "req-3",
    ])));
    harness.clock = ScriptedClock::new(vec![1000.0, 1000.0, 1000.0, 1000.0, 1002.0], vec![0.0]);
    harness.router.set_answers(vec![
        body_answer("chatcmpl-1"),
        RouterAnswer::Failure(RowFailure {
            status_code: Some(400),
            error_type: "BadRequestError".to_owned(),
            message: "bad row".to_owned(),
        }),
    ]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();

    let final_batch = harness.store.batch().unwrap();
    assert_eq!(final_batch.status, BatchStatus::Expired);
    assert_eq!(final_batch.expired_at, Some(1002));
    assert_eq!(
        final_batch.request_counts,
        Some(RequestCounts {
            completed: 1,
            failed: 2,
            total: 3,
        })
    );
    assert_eq!(final_batch.output_file_id.as_deref(), Some("file-output"));
    assert_eq!(final_batch.error_file_id.as_deref(), Some("file-error"));
    assert_eq!(harness.router.calls().len(), 2);

    let uploads = harness.uploader.uploads();
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[0].filename, "litellm_batch_abc123_output.jsonl");
    assert_eq!(uploads[1].filename, "litellm_batch_abc123_error.jsonl");
    assert_eq!(uploads[1].target_storage, "litellm_db");
    assert_eq!(uploads[1].target_model_names, vec!["gpt-4o".to_owned()]);
    let succeeded = uploaded_lines(&uploads[0]);
    assert_eq!(succeeded.len(), 1);
    assert_eq!(succeeded[0].custom_id, "req-1");
    let failed = uploaded_lines(&uploads[1]);
    assert_eq!(failed.len(), 2);
    assert_eq!(failed[0].custom_id, "req-2");
    assert_eq!(failed[0].response.as_ref().unwrap().status_code, 400);
    assert_eq!(failed[1].custom_id, "req-3");
    assert_eq!(failed[1].error.as_ref().unwrap().code, "batch_expired");
}

#[rstest]
#[case::unset(&[], 4)]
#[case::explicit_override(&[("LITELLM_EXECUTED_BATCH_CONCURRENCY", "7")], 7)]
#[case::empty_counts_as_unset(&[("LITELLM_EXECUTED_BATCH_CONCURRENCY", "")], 4)]
#[case::zero_clamps_to_one(&[("LITELLM_EXECUTED_BATCH_CONCURRENCY", "0")], 1)]
fn loads_settings(#[case] environment: &[(&str, &str)], #[case] concurrency: usize) {
    let lookup: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    let config = ConfigLoader { lookup }.load("{}").unwrap();
    let settings = ExecutedBatchRunnerSettings::from(config.sections.executed_batch_runner);
    assert_eq!(settings.concurrency, concurrency);
    assert_eq!(settings.heartbeat, Duration::from_secs(30));
    assert_eq!(settings.completion_window_seconds, 86_400);
}

#[test]
fn invalid_concurrency_is_a_config_error() {
    let lookup = BTreeMap::from([(
        "LITELLM_EXECUTED_BATCH_CONCURRENCY".to_owned(),
        "many".to_owned(),
    )]);
    let Err(error) = ConfigLoader { lookup }.load("{}") else {
        panic!("an invalid concurrency is a load error");
    };
    assert!(
        error
            .to_string()
            .contains("LITELLM_EXECUTED_BATCH_CONCURRENCY")
    );
}

#[tokio::test]
async fn cancel_refuses_a_missing_batch() {
    let harness = Harness::new();
    let input = ExecutedBatchRunnerInput::Cancel(CancelExecutedBatch {
        batch_id: "litellm_batch_unified".to_owned(),
        principal: PrincipalFacts::default(),
    });
    let error = harness.runner().execute(&input).await.unwrap_err();
    let RunnerError::Proxy(exception) = error else {
        panic!("a missing batch is a ProxyException");
    };
    assert_eq!(proxy_exception_status(&exception), 404);
    assert!(exception.message.contains("litellm_batch_unified"));
}

#[tokio::test]
async fn cancel_refuses_a_terminal_batch() {
    let harness = Harness::new();
    harness.store.set_batch(Some(batch_object(
        "litellm_batch_unified",
        BatchStatus::Completed,
    )));
    let input = ExecutedBatchRunnerInput::Cancel(CancelExecutedBatch {
        batch_id: "litellm_batch_unified".to_owned(),
        principal: PrincipalFacts::default(),
    });
    let error = harness.runner().execute(&input).await.unwrap_err();
    let RunnerError::Proxy(exception) = error else {
        panic!("a terminal batch is a ProxyException");
    };
    assert_eq!(proxy_exception_status(&exception), 400);
    assert!(exception.message.contains("'completed'"));
}

#[tokio::test]
async fn cancel_returns_an_already_cancelling_batch() {
    let harness = Harness::new();
    harness.store.set_batch(Some(batch_object(
        "litellm_batch_unified",
        BatchStatus::Cancelling,
    )));
    let input = ExecutedBatchRunnerInput::Cancel(CancelExecutedBatch {
        batch_id: "litellm_batch_unified".to_owned(),
        principal: PrincipalFacts::default(),
    });
    let result = harness.runner().execute(&input).await.unwrap();
    let ExecutedBatchRunnerResult::Cancelled(batch) = result else {
        panic!("cancel answers with the row");
    };
    assert_eq!(batch.status, BatchStatus::Cancelling);
    assert!(harness.store.cas_calls().is_empty());
}

#[tokio::test]
async fn cancel_retries_after_a_lost_cas() {
    let harness = Harness::new();
    harness.store.set_batch(Some(batch_object(
        "litellm_batch_unified",
        BatchStatus::InProgress,
    )));
    harness.store.script_cas(&[false, true]);
    let principal: PrincipalFacts = serde_json::from_str(r#"{"user_id":"user-7"}"#).unwrap();
    let input = ExecutedBatchRunnerInput::Cancel(CancelExecutedBatch {
        batch_id: "litellm_batch_unified".to_owned(),
        principal,
    });
    let result = harness.runner().execute(&input).await.unwrap();
    let ExecutedBatchRunnerResult::Cancelled(batch) = result else {
        panic!("cancel answers with the row");
    };
    assert_eq!(batch.status, BatchStatus::Cancelling);
    assert_eq!(batch.cancelling_at, Some(1000));
    let calls = harness.store.cas_calls();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].unchanged_status.as_deref(), Some("in_progress"));
    assert_eq!(calls[1].unchanged_status.as_deref(), Some("in_progress"));
    assert_eq!(calls[0].updated_by.as_deref(), Some("user-7"));
    assert_eq!(
        harness.store.batch().unwrap().status,
        BatchStatus::Cancelling
    );
}

#[tokio::test]
async fn advance_retries_after_a_lost_race() {
    let harness = Harness::new();
    harness.store.script_cas(&[false, true]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();
    assert_eq!(harness.store.loads(), 4);
    let calls = harness.store.cas_calls();
    assert_eq!(calls.len(), 4);
    assert_eq!(calls[0].unchanged_status.as_deref(), Some("validating"));
    assert_eq!(calls[0].written.status, BatchStatus::InProgress);
    assert_eq!(calls[1].written.status, BatchStatus::InProgress);
    assert_eq!(calls[2].written.status, BatchStatus::Finalizing);
    assert_eq!(calls[3].written.status, BatchStatus::Completed);
    assert_eq!(
        harness.store.batch().unwrap().status,
        BatchStatus::Completed
    );
}

#[tokio::test]
async fn a_completed_batch_is_not_advanced() {
    let mut harness = Harness::new();
    harness.clock = ScriptedClock::new(vec![1000.0], vec![0.0, 2.0]);
    harness.store.script_statuses(&["in_progress", "completed"]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();
    let final_batch = harness.store.batch().unwrap();
    assert_eq!(final_batch.status, BatchStatus::Completed);
    assert_eq!(final_batch.completed_at, None);
    assert_eq!(
        final_batch.request_counts,
        Some(RequestCounts {
            completed: 0,
            failed: 0,
            total: 2,
        })
    );
    assert!(harness.uploader.uploads().is_empty());
    assert_eq!(harness.router.calls().len(), 1);
}

#[tokio::test]
async fn missing_input_file_is_a_400() {
    let harness = Harness::new();
    harness.files.set_file(None);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    let error = harness.runner().execute(&input).await.unwrap_err();
    let RunnerError::Proxy(exception) = error else {
        panic!("a file LiteLLM does not hold is a ProxyException");
    };
    assert_eq!(proxy_exception_status(&exception), 400);
    assert!(
        exception
            .message
            .contains("LiteLLM does not hold the content")
    );
}

#[tokio::test]
async fn input_storage_refusal_is_a_400() {
    let mut harness = Harness::new();
    harness.storage = ScriptedStorage::new(StorageAnswer::Refused("unknown backend".to_owned()));
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    let error = harness.runner().execute(&input).await.unwrap_err();
    let RunnerError::Proxy(exception) = error else {
        panic!("a refused download is a ProxyException");
    };
    assert_eq!(proxy_exception_status(&exception), 400);
    assert!(exception.message.contains("unknown backend"));
}

#[tokio::test]
async fn input_storage_failure_is_a_storage_error() {
    let mut harness = Harness::new();
    harness.storage = ScriptedStorage::new(StorageAnswer::Failed("backend broke".to_owned()));
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    let error = harness.runner().execute(&input).await.unwrap_err();
    let RunnerError::Download(source) = error else {
        panic!("a failed download is a storage error");
    };
    assert_eq!(source.to_string(), "backend broke");
}

#[tokio::test(start_paused = true)]
async fn a_row_past_its_deadline_expires_while_it_runs() {
    let mut harness = Harness::new();
    harness.settings = settings(1, 1);
    harness.storage = ScriptedStorage::new(StorageAnswer::Content(input_lines(&["req-1"])));
    harness.uploader = ScriptedUploader::new(vec![Ok("file-error".to_owned())]);
    harness.router.set_answers(vec![RouterAnswer::Hang]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();
    let final_batch = harness.store.batch().unwrap();
    assert_eq!(final_batch.status, BatchStatus::Expired);
    assert_eq!(final_batch.expired_at, Some(1000));
    assert_eq!(
        final_batch.request_counts,
        Some(RequestCounts {
            completed: 0,
            failed: 1,
            total: 1,
        })
    );
    assert_eq!(harness.router.calls().len(), 1);
    let uploads = harness.uploader.uploads();
    assert_eq!(uploads.len(), 1);
    assert_eq!(uploads[0].filename, "litellm_batch_abc123_error.jsonl");
    assert_eq!(
        uploaded_lines(&uploads[0])[0].error.as_ref().unwrap().code,
        "batch_expired"
    );
}

#[tokio::test]
async fn input_parse_rejection_is_a_400() {
    let mut harness = Harness::new();
    harness.router.reject = Some("model_list is not allowed".to_owned());
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    let error = harness.runner().execute(&input).await.unwrap_err();
    let RunnerError::Proxy(exception) = error else {
        panic!("an invalid input file is a ProxyException");
    };
    assert_eq!(proxy_exception_status(&exception), 400);
    assert!(
        exception
            .message
            .starts_with("Invalid batch input file: line 1: ")
    );
}

#[tokio::test]
async fn missing_router_method_is_a_row_error() {
    let mut harness = Harness::new();
    harness.router = ScriptedRouter::new(Vec::new(), Vec::new(), Vec::new());
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();
    let uploads = harness.uploader.uploads();
    assert_eq!(uploads.len(), 1);
    let lines = uploaded_lines(&uploads[0]);
    assert_eq!(lines.len(), 2);
    let response = lines[0].response.as_ref().unwrap();
    assert_eq!(response.status_code, 500);
    let Json::Object(error) = response.body.get("error").unwrap() else {
        panic!("the row keeps an error body");
    };
    assert_eq!(error.get("type"), Some(&Json::Text("TypeError".to_owned())));
    assert_eq!(
        error.get("message"),
        Some(&Json::Text(
            "the router has no callable for /v1/chat/completions".to_owned()
        ))
    );
}

#[tokio::test]
async fn a_non_object_answer_is_a_row_error() {
    let harness = Harness::new();
    harness.router.set_answers(vec![
        RouterAnswer::Body("\"text\"".to_owned()),
        RouterAnswer::Body("\"text\"".to_owned()),
    ]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();
    let uploads = harness.uploader.uploads();
    let lines = uploaded_lines(&uploads[0]);
    let response = lines[0].response.as_ref().unwrap();
    let Json::Object(error) = response.body.get("error").unwrap() else {
        panic!("the row keeps an error body");
    };
    assert_eq!(
        error.get("message"),
        Some(&Json::Text(
            "Batch rows must return a single response object, got str".to_owned()
        ))
    );
}

#[tokio::test]
async fn create_uses_the_first_router_model_id() {
    let mut harness = Harness::new();
    harness.router = ScriptedRouter::new(
        vec!["deployment-1".to_owned(), "deployment-2".to_owned()],
        vec![RouterMethod::Completion],
        vec![body_answer("chatcmpl-1"), body_answer("chatcmpl-2")],
    );
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();
    assert_eq!(harness.files.stored()[0].model_object_id, "deployment-1");
}

#[tokio::test]
async fn create_without_model_ids_uses_the_model_name() {
    let mut harness = Harness::new();
    harness.router = ScriptedRouter::new(
        Vec::new(),
        vec![RouterMethod::Completion],
        vec![body_answer("chatcmpl-1"), body_answer("chatcmpl-2")],
    );
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();
    assert_eq!(harness.files.stored()[0].model_object_id, "gpt-4o");
}

#[tokio::test]
async fn upload_failure_fails_the_batch() {
    let mut harness = Harness::new();
    harness.uploader = ScriptedUploader::new(vec![Err("disk full".to_owned())]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();
    let final_batch = harness.store.batch().unwrap();
    assert_eq!(final_batch.status, BatchStatus::Failed);
    let errors = final_batch.errors.unwrap();
    let error = &errors.data.unwrap()[0];
    assert_eq!(error.code.as_deref(), Some("internal_error"));
    assert_eq!(error.message.as_deref(), Some("disk full"));
}

#[tokio::test]
async fn status_load_failure_fails_the_batch() {
    let harness = Harness::new();
    harness.store.script_status_error("store down");
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();
    let final_batch = harness.store.batch().unwrap();
    assert_eq!(final_batch.status, BatchStatus::Failed);
    let errors = final_batch.errors.unwrap();
    let error = &errors.data.unwrap()[0];
    assert_eq!(error.code.as_deref(), Some("internal_error"));
    assert_eq!(error.message.as_deref(), Some("store down"));
}

#[tokio::test(start_paused = true)]
async fn heartbeat_touches_while_rows_run() {
    let harness = Harness::new();
    harness.router.set_answers(vec![
        RouterAnswer::AfterBody {
            seconds: 45,
            body: serde_json::to_string(&answer_body("chatcmpl-1")).unwrap(),
        },
        RouterAnswer::AfterBody {
            seconds: 45,
            body: serde_json::to_string(&answer_body("chatcmpl-2")).unwrap(),
        },
    ]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.runner().execute(&input).await.unwrap();
    assert!(!harness.store.touches().is_empty());
    assert_eq!(
        harness.store.batch().unwrap().status,
        BatchStatus::Completed
    );
}
