#![cfg(test)]

mod support;

use std::collections::BTreeMap;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::batch_cost_finalize::Settings;
use betterlite_models::model_registration::JsonObject;
use rust_decimal::Decimal;
use tracing::Level;

use super::access::FileContentCall;
use super::error::BatchCostFinalizeError;
use super::fetch::fetch_output_file_content;
use super::{BatchCostFinalizeResult, BatchCostUsage};
use crate::api::batch_output_usage::BatchOutputProvider;

// a unified file id decodes to litellm_proxy:...;llm_output_file_id,file-real;llm_output_file_model_id,model-123
const UNIFIED_ID: &str = "bGl0ZWxsbV9wcm94eTphcHBsaWNhdGlvbi9qc29ubDt1bmlmaWVkX2lkLGFiYzEyMzt0YXJnZXRfbW9kZWxfbmFtZXMsZ3B0LTRvO2xsbV9vdXRwdXRfZmlsZV9pZCxmaWxlLXJlYWw7bGxtX291dHB1dF9maWxlX21vZGVsX2lkLG1vZGVsLTEyMw";
// the same unified id before its output fields were filled in
const UNIFIED_WITHOUT_OUTPUT_ID: &str = "bGl0ZWxsbV9wcm94eTphcHBsaWNhdGlvbi9qc29ubDt1bmlmaWVkX2lkLGFiYzEyMzt0YXJnZXRfbW9kZWxfbmFtZXMsZ3B0LTRv";
// "litellm:file-model;model,gpt-4o" with the file- prefix the uploader writes
const MODEL_ENCODED_ID: &str = "file-bGl0ZWxsbTpmaWxlLW1vZGVsO21vZGVsLGdwdC00bw";

const LITELLM_PARAMS: &str = r#"{
"api_key":"sk-test",
"api_base":"https://azure.example.test",
"api_version":"2024-02-01",
"organization":"org-test",
"azure_ad_token":"ad-token",
"azure_ad_token_provider":null,
"vertex_project":"project-test",
"vertex_location":"us-central1",
"vertex_credentials":"{\"type\":\"service_account\"}",
"gcs_bucket_name":"bucket-gcs",
"bucket_name":"bucket-s3",
"s3_endpoint_url":"https://s3.example.test",
"s3_region_name":"us-east-1",
"timeout":30,
"max_retries":2,
"_litellm_internal_model_credentials":{"api_key":"sk-internal"},
"aws_region_name":"us-east-1",
"aws_access_key_id":"AKIA_TEST",
"aws_secret_access_key":"secret-test",
"aws_session_token":"session-test",
"aws_session_name":"session",
"aws_profile_name":"profile",
"aws_role_name":"role",
"aws_web_identity_token":"identity",
"aws_sts_endpoint":"https://sts.example.com",
"aws_external_id":"external",
"aws_session_tags":["a=b"],
"aws_bedrock_runtime_endpoint":"https://bedrock.example.test",
"aws_bedrock_project_id":"project",
"model":"gpt-4o",
"temperature":0.2,
"metadata":{"team":"a"},
"file_id":"file-ignored",
"custom_llm_provider":"azure"
}"#;

const FILE_CREDENTIALS: &str = r#"{
"api_key":"sk-test",
"api_base":"https://azure.example.test",
"api_version":"2024-02-01",
"organization":"org-test",
"azure_ad_token":"ad-token",
"azure_ad_token_provider":null,
"vertex_project":"project-test",
"vertex_location":"us-central1",
"vertex_credentials":"{\"type\":\"service_account\"}",
"gcs_bucket_name":"bucket-gcs",
"bucket_name":"bucket-s3",
"s3_endpoint_url":"https://s3.example.test",
"s3_region_name":"us-east-1",
"timeout":30,
"max_retries":2,
"_litellm_internal_model_credentials":{"api_key":"sk-internal"},
"aws_region_name":"us-east-1",
"aws_access_key_id":"AKIA_TEST",
"aws_secret_access_key":"secret-test",
"aws_session_token":"session-test",
"aws_session_name":"session",
"aws_profile_name":"profile",
"aws_role_name":"role",
"aws_web_identity_token":"identity",
"aws_sts_endpoint":"https://sts.example.com",
"aws_external_id":"external",
"aws_session_tags":["a=b"],
"aws_bedrock_runtime_endpoint":"https://bedrock.example.test",
"aws_bedrock_project_id":"project"
}"#;

fn params() -> JsonObject {
    serde_json::from_str(LITELLM_PARAMS).expect("the litellm params decode")
}

fn credentials() -> JsonObject {
    serde_json::from_str(FILE_CREDENTIALS).expect("the file credentials decode")
}

#[derive(Debug, Clone, Copy)]
enum Expected {
    Pending,
    EmptyFinal,
    Costed,
}

#[rstest::rstest]
#[case::in_progress("in_progress", None, None, Expected::Pending)]
#[case::validating_with_an_output_file("validating", Some("file-out"), None, Expected::Pending)]
#[case::completed_without_an_output_file_or_counts("completed", None, None, Expected::Pending)]
#[case::completed_with_no_requests("completed", None, Some((0, 0)), Expected::Pending)]
#[case::completed_with_completed_requests("completed", None, Some((3, 2)), Expected::Pending)]
#[case::completed_with_every_request_failed("completed", None, Some((3, 0)), Expected::EmptyFinal)]
#[case::completed_with_an_output_file("completed", Some("file-out"), None, Expected::Costed)]
#[case::complete_with_an_output_file("complete", Some("file-out"), Some((1, 1)), Expected::Costed)]
#[case::failed_without_an_output_file("failed", None, None, Expected::EmptyFinal)]
#[case::cancelled_without_an_output_file("cancelled", None, Some((2, 0)), Expected::EmptyFinal)]
#[case::expired_without_an_output_file("expired", None, None, Expected::EmptyFinal)]
#[tokio::test]
async fn batch_cost_not_final(
    #[case] status: &str,
    #[case] output_file_id: Option<&str>,
    #[case] request_counts: Option<(i64, i64)>,
    #[case] expected: Expected,
) {
    let input = support::input(status, output_file_id, None, request_counts);
    let outcome = support::finalize(
        &input,
        Settings::default(),
        &[("file-out", support::SUCCESS_LINE)],
    )
    .await;
    let result = outcome.result.expect("finalizing the batch succeeds");
    match expected {
        Expected::Pending => {
            assert_eq!(result, BatchCostFinalizeResult::Pending);
            assert!(outcome.calls.is_empty(), "a pending batch reads no file");
        }
        Expected::EmptyFinal => {
            assert_eq!(
                result,
                BatchCostFinalizeResult::Final(Box::new(BatchCostUsage::empty(0)))
            );
            assert!(
                outcome.calls.is_empty(),
                "a batch with no output file reads nothing"
            );
        }
        Expected::Costed => {
            let BatchCostFinalizeResult::Final(usage) = result else {
                panic!("a terminal batch with an output file is final");
            };
            assert_eq!(usage.successful_requests, 1);
            assert_eq!(outcome.calls.len(), 1, "the output file is read once");
            assert_eq!(outcome.calls[0].file_id, "file-out");
        }
    }
}

#[tokio::test]
async fn completed_batch_cost() {
    let mut input = support::input("completed", Some("file-out"), None, Some((2, 1)));
    input.model_info = Some(support::batch_model_info());
    let content = [support::SUCCESS_LINE, support::FAILED_LINE].join("\n");
    let outcome = support::finalize(
        &input,
        Settings::default(),
        &[("file-out", content.as_str())],
    )
    .await;
    let result = outcome.result.expect("the completed batch is costed");
    let BatchCostFinalizeResult::Final(usage) = result else {
        panic!("a completed batch with an output file is final");
    };
    assert_eq!(usage.cost, Decimal::new(625, 2));
    assert_eq!(usage.prompt_cost, Decimal::new(5, 0));
    assert_eq!(usage.completion_cost, Decimal::new(125, 2));
    assert_eq!(usage.usage, support::totals(10, 5, 15));
    assert_eq!(usage.models, vec!["gpt-4o".to_owned()]);
    assert_eq!(usage.successful_requests, 1);
    assert_eq!(usage.failed_requests, 1);
    assert_eq!(
        outcome.calls,
        vec![FileContentCall {
            file_id: "file-out".to_owned(),
            custom_llm_provider: "openai".to_owned(),
            credentials: JsonObject::new(),
        }]
    );
}

#[rstest::rstest]
#[case::no_error_file(None, None, 0, 1)]
#[case::blank_lines_count_nothing(Some("file-error"), Some("\n   \n\t\n\x0b\n\x0c\n"), 0, 2)]
#[case::one_request_per_nonempty_line(
    Some("file-error"),
    Some("{\"a\":1}\n\n   {\"b\":2}\r\n"),
    2,
    2
)]
#[case::an_empty_error_file_counts_nothing(Some("file-error"), Some(""), 0, 2)]
#[case::an_unreadable_error_file_counts_nothing(Some("file-error"), None, 0, 2)]
#[case::a_non_json_line_without_a_trailing_newline_counts_one(
    Some("file-error"),
    Some("not json"),
    1,
    2
)]
#[tokio::test]
async fn error_file_request_count(
    #[case] error_file_id: Option<&str>,
    #[case] error_content: Option<&str>,
    #[case] error_failures: usize,
    #[case] fetches: usize,
) {
    let input = support::input("completed", Some("file-out"), error_file_id, Some((3, 2)));
    let content = [support::SUCCESS_LINE, support::FAILED_LINE].join("\n");
    let mut contents = vec![("file-out", content.as_str())];
    if let Some(text) = error_content {
        contents.push(("file-error", text));
    }
    let outcome = support::finalize(&input, Settings::default(), &contents).await;
    let result = outcome
        .result
        .expect("an unreadable error file never fails the run");
    let BatchCostFinalizeResult::Final(usage) = result else {
        panic!("a completed batch with an output file is final");
    };
    assert_eq!(usage.successful_requests, 1);
    assert_eq!(usage.failed_requests, error_failures.saturating_add(1));
    assert_eq!(outcome.calls.len(), fetches);
    assert_eq!(outcome.calls[0].file_id, "file-out");
    if fetches == 2 {
        assert_eq!(outcome.calls[1].file_id, "file-error");
    }
}

#[rstest::rstest]
#[case::unified_id(UNIFIED_ID, BatchOutputProvider::Openai, "file-real")]
#[case::model_encoded_id(MODEL_ENCODED_ID, BatchOutputProvider::Azure, "file-model")]
#[case::raw_id("file-raw", BatchOutputProvider::Openai, "file-raw")]
#[case::unified_id_without_the_output_field(
    UNIFIED_WITHOUT_OUTPUT_ID,
    BatchOutputProvider::Openai,
    UNIFIED_WITHOUT_OUTPUT_ID
)]
#[tokio::test]
async fn managed_output_file_crede_f598(
    #[case] output_file_id: &str,
    #[case] provider: BatchOutputProvider,
    #[case] expected_file_id: &str,
) {
    let mut input = support::input("completed", Some(output_file_id), None, None);
    input.provider = provider;
    input.litellm_params = params();
    let outcome = support::finalize(
        &input,
        Settings::default(),
        &[(expected_file_id, support::FAILED_LINE)],
    )
    .await;
    let result = outcome.result.expect("the output file is read");
    assert!(matches!(result, BatchCostFinalizeResult::Final(_)));
    assert_eq!(
        outcome.calls,
        vec![FileContentCall {
            file_id: expected_file_id.to_owned(),
            custom_llm_provider: provider.slug().to_owned(),
            credentials: credentials(),
        }]
    );
}

#[test]
fn extraction_logs_the_resolved_id_and_the_fallback() {
    let unified = support::input("completed", Some(UNIFIED_ID), None, None);
    let (outcome, logs) = support::captured(
        &unified,
        Settings::default(),
        &[("file-real", support::FAILED_LINE)],
    );
    outcome.result.expect("the unified id is read");
    assert_eq!(outcome.calls[0].file_id, "file-real");
    assert!(support::logged(
        &logs,
        Level::DEBUG,
        "Extracted LLM output file ID from unified file ID: file-real"
    ));

    let broken = support::input("completed", Some(UNIFIED_WITHOUT_OUTPUT_ID), None, None);
    let (broken_outcome, broken_logs) = support::captured(
        &broken,
        Settings::default(),
        &[(UNIFIED_WITHOUT_OUTPUT_ID, support::FAILED_LINE)],
    );
    broken_outcome
        .result
        .expect("the unresolvable id falls back to itself");
    assert_eq!(broken_outcome.calls[0].file_id, UNIFIED_WITHOUT_OUTPUT_ID);
    assert!(support::logged(
        &broken_logs,
        Level::ERROR,
        "Failed to extract LLM output file ID from unified file ID"
    ));
}

#[test]
fn an_unreadable_error_file_logs_at_debug() {
    let input = support::input("completed", Some("file-out"), Some("file-error"), None);
    let (outcome, logs) = support::captured(
        &input,
        Settings::default(),
        &[("file-out", support::FAILED_LINE)],
    );
    let result = outcome
        .result
        .expect("the unreadable error file is skipped");
    let BatchCostFinalizeResult::Final(usage) = result else {
        panic!("a completed batch with an output file is final");
    };
    assert_eq!(usage.failed_requests, 1);
    assert!(support::logged(
        &logs,
        Level::DEBUG,
        "Failed to fetch batch error file"
    ));
}

#[tokio::test]
async fn missing_output_file() {
    let input = support::input("failed", None, Some("file-error"), None);
    let outcome = support::finalize(
        &input,
        Settings::default(),
        &[("file-error", "{\"a\":1}\n{\"b\":2}\n")],
    )
    .await;
    let result = outcome
        .result
        .expect("a failed batch without an output file is priced empty");
    assert_eq!(
        result,
        BatchCostFinalizeResult::Final(Box::new(BatchCostUsage::empty(2)))
    );
    assert_eq!(outcome.calls.len(), 1);
    assert_eq!(outcome.calls[0].file_id, "file-error");

    let no_output = support::input("completed", None, None, Some((2, 0)));
    let files = support::ScriptedFiles::new(&[]);
    let error = fetch_output_file_content(&files, &no_output)
        .await
        .expect_err("a missing output file cannot be read");
    assert_eq!(
        error.to_string(),
        "Output file id is None cannot retrieve file content"
    );
    assert!(matches!(&error, BatchCostFinalizeError::MissingOutputFile));

    let unreadable = support::input("completed", Some("file-out"), None, None);
    let unreadable_error = fetch_output_file_content(&files, &unreadable)
        .await
        .expect_err("an unscripted output file cannot be read");
    assert!(matches!(
        &unreadable_error,
        BatchCostFinalizeError::File { .. }
    ));
    assert!(unreadable_error.to_string().contains("file-out"));
}

#[rstest::rstest]
#[case::unset_defaults_off("{}", false)]
#[case::explicit_true(
    "litellm_settings:\n  disable_vertex_batch_output_transformation: true\n",
    true
)]
#[case::explicit_false(
    "litellm_settings:\n  disable_vertex_batch_output_transformation: false\n",
    false
)]
#[case::null_is_off(
    "litellm_settings:\n  disable_vertex_batch_output_transformation: null\n",
    false
)]
fn loads_settings(#[case] source: &str, #[case] disabled: bool) {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let config = ConfigLoader { lookup }
        .load(source)
        .expect("the vertex batch output setting loads");
    assert_eq!(
        config
            .sections
            .batch_cost_finalize
            .disable_output_transformation,
        disabled
    );
}

#[test]
fn an_unreadable_setting_is_a_load_error() {
    let lookup: BTreeMap<String, String> = BTreeMap::new();
    let error = ConfigLoader { lookup }
        .load("litellm_settings:\n  disable_vertex_batch_output_transformation: maybe\n")
        .expect_err("a text value is not a bool");
    assert_eq!(error.category(), "yaml");
}

#[derive(Debug, Clone, Copy)]
struct Metrics {
    successful: usize,
    failed: usize,
    cost: Decimal,
}

#[rstest::rstest]
#[case::provider_not_vertex("openai", Some("gemini"), true, "native", Metrics { successful: 0, failed: 1, cost: Decimal::ZERO })]
#[case::named_model_with_the_flag_reads_native("vertex_ai", Some("gemini"), true, "standard", Metrics { successful: 0, failed: 1, cost: Decimal::ZERO })]
#[case::named_model_without_the_flag_reads_standard("vertex_ai", Some("gemini"), false, "standard", Metrics { successful: 1, failed: 0, cost: Decimal::new(625, 2) })]
#[case::unnamed_native_row("vertex_ai", None, false, "native", Metrics { successful: 1, failed: 0, cost: Decimal::ZERO })]
#[case::unnamed_standard_row_with_the_flag("vertex_ai", None, true, "standard", Metrics { successful: 1, failed: 0, cost: Decimal::new(625, 2) })]
#[tokio::test]
async fn native_vertex_rows_are_detected(
    #[case] provider_name: &str,
    #[case] model_name: Option<&str>,
    #[case] disable_output_transformation: bool,
    #[case] row_kind: &str,
    #[case] expected: Metrics,
) {
    let mut input = support::vertex_input(model_name);
    input.provider = match provider_name {
        "openai" => BatchOutputProvider::Openai,
        "vertex_ai" => BatchOutputProvider::VertexAi,
        other => panic!("unknown provider {other}"),
    };
    let row = match row_kind {
        "native" => support::NATIVE_ROW,
        "standard" => support::SUCCESS_LINE,
        other => panic!("unknown row {other}"),
    };
    let settings = Settings {
        disable_output_transformation,
    };
    let outcome = support::finalize(&input, settings, &[("file-out", row)]).await;
    let result = outcome.result.expect("the batch is finalized");
    let BatchCostFinalizeResult::Final(usage) = result else {
        panic!("a completed batch with an output file is final");
    };
    assert_eq!(usage.successful_requests, expected.successful);
    assert_eq!(usage.failed_requests, expected.failed);
    assert_eq!(usage.cost, expected.cost);
}

#[tokio::test]
async fn native_vertex_uses_the_first_parsed_row() {
    let input = support::vertex_input(None);
    let content = ["not json", support::SUCCESS_LINE, support::NATIVE_ROW].join("\n");
    let outcome = support::finalize(
        &input,
        Settings::default(),
        &[("file-out", content.as_str())],
    )
    .await;
    let result = outcome.result.expect("the batch is finalized");
    let BatchCostFinalizeResult::Final(usage) = result else {
        panic!("a completed batch with an output file is final");
    };
    assert_eq!(usage.successful_requests, 1);
    assert_eq!(usage.failed_requests, 1);
    assert_eq!(usage.cost, Decimal::new(625, 2));
    assert_eq!(usage.usage, support::totals(10, 5, 15));
    assert_eq!(usage.models, vec!["gpt-4o".to_owned()]);
}

#[tokio::test]
async fn native_vertex_rows_report_the_row_model() {
    let input = support::vertex_input(None);
    let outcome = support::finalize(
        &input,
        Settings::default(),
        &[("file-out", support::NATIVE_ROW)],
    )
    .await;
    let result = outcome.result.expect("the native row batch is finalized");
    let BatchCostFinalizeResult::Final(usage) = result else {
        panic!("a completed batch with an output file is final");
    };
    assert_eq!(usage.usage, support::totals(10, 5, 15));
    assert_eq!(usage.models, vec!["gemini-native".to_owned()]);
}
