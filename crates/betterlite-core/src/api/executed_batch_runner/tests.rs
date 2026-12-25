#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use betterlite_config::loader::ConfigLoader;
use betterlite_db::auxiliary_repository::batch::{BatchUnchanged, ManagedBatchRepository};
use betterlite_db::auxiliary_repository::repository::TableError;
use betterlite_models::decisions::Json;
use betterlite_openai::batches::records::{
    BatchEndpoint as StoredEndpoint, BatchObject, BatchStatus, RequestCounts,
};
use betterlite_redis::config_sync::publish::PublishChange;
use chrono::DateTime;
use rstest::rstest;
use rust_decimal::Decimal;

use crate::api::executed_batch_input::parse::BatchEndpoint as InputEndpoint;
use crate::api::executed_batch_input::row::{EXPIRED_MESSAGE, RowFailure, proxy_exception_status};
use crate::api::executed_batch_input::transition::BatchStatus as TransitionStatus;
use crate::api::executed_batch_runner::error::ExecutedBatchRunnerError;
use crate::api::executed_batch_runner::ports::{BatchStore, RouterMethod};
use crate::api::executed_batch_runner::records::{
    BatchUpdate, OptionalFileUpdate, apply_update, endpoint_name, failure_errors, status_name,
};
use crate::api::executed_batch_runner::{
    BatchRun, CancelExecutedBatch, ExecutedBatchRunnerInput, ExecutedBatchRunnerResult,
    ExecutedBatchRunnerSettings, FailAbandonedExecutedBatch, RUNNER_LOST_MESSAGE,
};
use crate::api::request_principal_metadata::PrincipalFacts;

mod clock_status;
mod support;

use self::support::{
    Harness, RouterAnswer, ScriptedClock, ScriptedRouter, ScriptedStorage, ScriptedUploader,
    StorageAnswer, TestRunnerError, answer_body, assert_completed_batch, assert_created_batch,
    assert_creation_metric, assert_partial_uploads, assert_published_output,
    assert_result_file_uploads, assert_row_dispatch, assert_stored_batch_row, batch_object,
    body_answer, create_input, input_lines, settings, uploaded_lines,
};

#[tokio::test]
async fn executed_batch_success() {
    let harness = Harness::new();
    let input =
        ExecutedBatchRunnerInput::Create(create_input("gpt-4o", Some(vec!["tag-a".to_owned()])));
    let runner = harness.runner();
    let result = runner.execute(&input).await.unwrap();
    let ExecutedBatchRunnerResult::Created(created) = result else {
        panic!("create answers with the created batch");
    };
    assert_created_batch(&created);
    assert!(harness.router.calls().is_empty());
    runner.run(&created.run).await;
    assert_stored_batch_row(&harness);
    assert_completed_batch(&harness);
    assert_published_output(&harness);
    assert_row_dispatch(&harness);
    assert_creation_metric(&harness);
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
    harness.execute(&input).await.unwrap();

    let final_batch = harness.store.batch().unwrap();
    assert_eq!(final_batch.status, BatchStatus::Completed);
    let counts = final_batch.request_counts.as_ref().unwrap();
    assert_eq!((counts.completed, counts.failed, counts.total), (1, 1, 2));
    assert_eq!(final_batch.output_file_id.as_deref(), Some("file-output"));
    assert_eq!(final_batch.error_file_id.as_deref(), Some("file-error"));
    assert_partial_uploads(&harness);
}

#[tokio::test]
async fn batch_cancel_race() {
    let mut harness = Harness::new();
    harness.clock = ScriptedClock::new(vec![1000.0_f64], vec![0.0_f64, 2.0_f64]);
    harness
        .store
        .script_statuses(&["in_progress", "cancelling"]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.execute(&input).await.unwrap();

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

    harness.execute(&input).await.unwrap();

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
    let result = harness.execute(&input).await.unwrap();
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

    BatchStore::load_batch(&repository, &batch.id)
        .await
        .unwrap_err();
    BatchStore::load_status(&repository, &batch.id)
        .await
        .unwrap_err();
    BatchStore::compare_and_set(&repository, &batch, &BatchUnchanged::default(), None)
        .await
        .unwrap_err();
    BatchStore::touch(&repository, &batch.id, None)
        .await
        .unwrap_err();
}

#[test]
fn stored_batch_preserves_the_typed_row() {
    let batch = batch_object("litellm_batch_1", BatchStatus::InProgress);
    let write = super::ports::stored_batch(&batch).unwrap();
    assert_eq!(write.id, batch.id);
    assert_eq!(write.status, "in_progress");
    assert_eq!(
        serde_json::from_str::<BatchObject>(&write.file_object).unwrap(),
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
    let mut run = BatchRun {
        unified_batch_id: "litellm_batch_unified".to_owned(),
        llm_batch_id: "litellm_batch_abc123".to_owned(),
        model: "gpt-4o".to_owned(),
        endpoint: InputEndpoint::ChatCompletions,
        lines: Vec::new(),
        principal: PrincipalFacts::default(),
        request_tags: Vec::new(),
        deadline: 0.0,
    };
    let without_key = super::rows::row_metadata(&run).unwrap();
    assert_eq!(without_key.get("user_api_key"), Some(&Json::Null));
    run.principal = serde_json::from_str(r#"{"api_key":"key"}"#).unwrap();
    let with_key = super::rows::row_metadata(&run).unwrap();
    assert_eq!(
        with_key.get("user_api_key"),
        Some(&Json::Text("key".to_owned()))
    );
}

#[rstest]
#[case::validating(BatchStatus::Validating, "validating")]
#[case::failed(BatchStatus::Failed, "failed")]
#[case::in_progress(BatchStatus::InProgress, "in_progress")]
#[case::finalizing(BatchStatus::Finalizing, "finalizing")]
#[case::completed(BatchStatus::Completed, "completed")]
#[case::expired(BatchStatus::Expired, "expired")]
#[case::cancelling(BatchStatus::Cancelling, "cancelling")]
#[case::cancelled(BatchStatus::Cancelled, "cancelled")]
fn status_names_cover_stored_values(#[case] status: BatchStatus, #[case] name: &str) {
    assert_eq!(status_name(status), name);
}

#[rstest]
#[case::chat_completions(StoredEndpoint::ChatCompletions, "/v1/chat/completions")]
#[case::embeddings(StoredEndpoint::Embeddings, "/v1/embeddings")]
#[case::completions(StoredEndpoint::Completions, "/v1/completions")]
#[case::responses(StoredEndpoint::Responses, "/v1/responses")]
#[case::ocr(StoredEndpoint::Ocr, "/v1/ocr")]
#[case::image_generations(StoredEndpoint::ImageGenerations, "/v1/images/generations")]
#[case::image_edits(StoredEndpoint::ImageEdits, "/v1/images/edits")]
#[case::video_generations(StoredEndpoint::VideoGenerations, "/v1/videos/generations")]
#[case::videos(StoredEndpoint::Videos, "/v1/videos")]
#[case::video_edits(StoredEndpoint::VideoEdits, "/v1/videos/edits")]
#[case::video_extensions(StoredEndpoint::VideoExtensions, "/v1/videos/extensions")]
fn endpoint_paths_cover_stored_values(#[case] endpoint: StoredEndpoint, #[case] path: &str) {
    assert_eq!(endpoint_name(endpoint), path);
}

#[rstest]
#[case::chat_completions(InputEndpoint::ChatCompletions, RouterMethod::Completion)]
#[case::completions(InputEndpoint::Completions, RouterMethod::TextCompletion)]
#[case::embeddings(InputEndpoint::Embeddings, RouterMethod::Embedding)]
#[case::responses(InputEndpoint::Responses, RouterMethod::Responses)]
fn endpoint_router_methods_cover_all_supported_values(
    #[case] endpoint: InputEndpoint,
    #[case] method: RouterMethod,
) {
    assert_eq!(RouterMethod::for_endpoint(endpoint), method);
}

#[rstest]
#[case::in_progress(TransitionStatus::InProgress, BatchStatus::InProgress)]
#[case::finalizing(TransitionStatus::Finalizing, BatchStatus::Finalizing)]
#[case::completed(TransitionStatus::Completed, BatchStatus::Completed)]
#[case::failed(TransitionStatus::Failed, BatchStatus::Failed)]
#[case::cancelling(TransitionStatus::Cancelling, BatchStatus::Cancelling)]
#[case::cancelled(TransitionStatus::Cancelled, BatchStatus::Cancelled)]
#[case::expired(TransitionStatus::Expired, BatchStatus::Expired)]
fn status_conversion_covers_all_supported_values(
    #[case] transition: TransitionStatus,
    #[case] status: BatchStatus,
) {
    assert_eq!(BatchStatus::from(transition), status);
}

#[test]
fn updates_optional_batch_fields() {
    let mut batch = batch_object("litellm_batch_update", BatchStatus::InProgress);
    let update = BatchUpdate {
        errors: Some(failure_errors("internal_error", "failure")),
        output_file_id: OptionalFileUpdate::Set(Some("output".to_owned())),
        error_file_id: OptionalFileUpdate::Set(None),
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
    let result = harness.execute(&input).await.unwrap();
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
    harness.execute(&input).await.unwrap();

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
    harness.clock = ScriptedClock::new(
        vec![1000.0_f64, 1000.0_f64, 1000.0_f64, 1000.0_f64, 1002.0_f64],
        vec![0.0_f64],
    );
    harness.router.set_answers(vec![
        body_answer("chatcmpl-1"),
        RouterAnswer::Failure(RowFailure {
            status_code: Some(400),
            error_type: "BadRequestError".to_owned(),
            message: "bad row".to_owned(),
        }),
    ]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.execute(&input).await.unwrap();

    let final_batch = harness.store.batch().unwrap();
    assert_eq!(final_batch.status, BatchStatus::Expired);
    assert_eq!(final_batch.expired_at, Some(1002));
    let counts = final_batch.request_counts.as_ref().unwrap();
    assert_eq!((counts.completed, counts.failed, counts.total), (1, 2, 3));
    assert_eq!(final_batch.output_file_id.as_deref(), Some("file-output"));
    assert_eq!(final_batch.error_file_id.as_deref(), Some("file-error"));
    assert_eq!(harness.router.calls().len(), 2);
    assert_result_file_uploads(&harness);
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
    let error: TestRunnerError = harness.execute(&input).await.unwrap_err();
    let ExecutedBatchRunnerError::Proxy(exception) = error else {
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
    let error: TestRunnerError = harness.execute(&input).await.unwrap_err();
    let ExecutedBatchRunnerError::Proxy(exception) = error else {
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
    let result = harness.execute(&input).await.unwrap();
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
    let result = harness.execute(&input).await.unwrap();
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
    harness.execute(&input).await.unwrap();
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
    harness.clock = ScriptedClock::new(vec![1000.0_f64], vec![0.0_f64, 2.0_f64]);
    harness.store.script_statuses(&["in_progress", "completed"]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.execute(&input).await.unwrap();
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
    let error: TestRunnerError = harness.execute(&input).await.unwrap_err();
    let ExecutedBatchRunnerError::Proxy(exception) = error else {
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
    let error: TestRunnerError = harness.execute(&input).await.unwrap_err();
    let ExecutedBatchRunnerError::Proxy(exception) = error else {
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
    let error: TestRunnerError = harness.execute(&input).await.unwrap_err();
    let ExecutedBatchRunnerError::Download(source) = error else {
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
    harness.execute(&input).await.unwrap();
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
    let error: TestRunnerError = harness.execute(&input).await.unwrap_err();
    let ExecutedBatchRunnerError::Proxy(exception) = error else {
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
    harness.execute(&input).await.unwrap();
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
    harness.execute(&input).await.unwrap();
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
    harness.execute(&input).await.unwrap();
    let requests = harness.files.unified_batch_requests();
    assert_eq!(requests[0].1, "deployment-1");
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
    harness.execute(&input).await.unwrap();
    let requests = harness.files.unified_batch_requests();
    assert_eq!(requests[0].1, "gpt-4o");
}

#[tokio::test]
async fn upload_failure_fails_the_batch() {
    let mut harness = Harness::new();
    harness.uploader = ScriptedUploader::new(vec![Err("disk full".to_owned())]);
    let input = ExecutedBatchRunnerInput::Create(create_input("gpt-4o", None));
    harness.execute(&input).await.unwrap();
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
    harness.execute(&input).await.unwrap();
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
    harness.execute(&input).await.unwrap();
    assert!(!harness.store.touches().is_empty());
    assert_eq!(
        harness.store.batch().unwrap().status,
        BatchStatus::Completed
    );
}
