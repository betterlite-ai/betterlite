#![cfg(test)]

mod decoding;
mod files_api;
mod provider_flow;
mod rows;
mod support;
mod transitions;

use std::fs;
use std::path::{Path, PathBuf};

use rstest::rstest;

use crate::api::api_boundaries::ApiLimits;

use self::support::{CHAT, CHAT_ROW, Fixture, ParseInput, body, row_json};

use super::BatchInputLine;
use super::PostMethod;
use super::decode::DecodeError;
use super::decode_executed_batch_input;
use super::parse::{AcceptEveryBody, BatchEndpoint, ParsedBatchInput, parse_batch_input};
use super::row::{RowErrorDetail, RowErrorEnvelope};
use super::transition::BatchStatus;

#[rstest]
#[case::prefixed_model(r#"{"model": "hosted_vllm/llama"}"#, Some("hosted_vllm"))]
#[case::another_provider(r#"{"model": "openai/gpt-4o"}"#, None)]
#[case::explicit_provider_wins(
    r#"{"custom_llm_provider": "hosted_vllm", "model": "litellm-model"}"#,
    Some("hosted_vllm")
)]
#[case::explicit_provider_outside_the_set(
    r#"{"custom_llm_provider": "openai", "model": "hosted_vllm/llama"}"#,
    None
)]
#[case::an_empty_explicit_provider(
    r#"{"custom_llm_provider": "", "model": "hosted_vllm/llama"}"#,
    None
)]
#[case::a_null_explicit_provider(
    r#"{"custom_llm_provider": null, "model": "hosted_vllm/llama"}"#,
    Some("hosted_vllm")
)]
#[case::a_numeric_explicit_provider(
    r#"{"custom_llm_provider": 5, "model": "hosted_vllm/llama"}"#,
    Some("hosted_vllm")
)]
#[case::an_unmappable_model(r#"{"model": "not-a-known-model"}"#, None)]
#[case::a_missing_model("{}", None)]
fn executed_provider_selection(#[case] credentials: &str, #[case] expected: Option<&str>) {
    let fixture = Fixture::new(
        &[("HOSTED_VLLM_API_BASE", "http://vllm.test/v1")],
        None,
        &[],
        false,
    );
    assert_eq!(fixture.provider(&body(credentials)).as_deref(), expected);
}

#[test]
fn batch_row_post_only() {
    let fixture = Fixture::new(&[], None, &[], false);
    let decoded = fixture.decode(CHAT_ROW).expect("the row decodes");
    assert_eq!(
        decoded,
        BatchInputLine {
            custom_id: "a".to_owned(),
            method: PostMethod::Post,
            url: CHAT.to_owned(),
            body: body(r#"{"model": "hosted_vllm/llama", "messages": []}"#),
        }
    );
    let get_row = CHAT_ROW.replace("\"POST\"", "\"GET\"");
    assert_eq!(fixture.decode(&get_row), None);
    let lowercase_row = CHAT_ROW.replace("\"POST\"", "\"post\"");
    assert_eq!(fixture.decode(&lowercase_row), None);
}

#[test]
fn unsupported_row_url() {
    let content = format!(
        "\n{}\n\n{}\n",
        row_json("a", CHAT, r#"{"model":"m"}"#),
        row_json("b", "/v1/embeddings", r#"{"model":"m"}"#),
    );
    let fixture = Fixture::new(&[], None, &[], false);
    assert_eq!(
        fixture.parse_invalid(ParseInput {
            content: &content,
            endpoint: BatchEndpoint::ChatCompletions,
            model: "m",
            allow: false,
        }),
        Some(4)
    );
    let parsed = parse_batch_input(
        content.as_bytes(),
        BatchEndpoint::ChatCompletions,
        &AcceptEveryBody,
        &ApiLimits::default(),
    )
    .expect("the parser cannot hit a limit here");
    let ParsedBatchInput::Invalid(invalid) = parsed else {
        panic!("the second row names another endpoint");
    };
    assert_eq!(invalid.line_number, Some(4));
    assert_eq!(
        invalid.reason,
        format!("url \"/v1/embeddings\" does not match the batch endpoint \"{CHAT}\"")
    );
}

#[test]
fn unsafe_row_body() {
    let fixture = Fixture::new(&[], None, &[], false);
    let content = row_json(
        "a",
        CHAT,
        r#"{"model": "hosted_vllm/llama", "workspace_id": "ws-1"}"#,
    );
    assert_eq!(
        fixture.parse_invalid(ParseInput {
            content: &content,
            endpoint: BatchEndpoint::ChatCompletions,
            model: "hosted_vllm/llama",
            allow: false,
        }),
        Some(1)
    );
    let lines = fixture.parse_lines(ParseInput {
        content: &content,
        endpoint: BatchEndpoint::ChatCompletions,
        model: "hosted_vllm/llama",
        allow: true,
    });
    assert_eq!(lines.len(), 1);
    assert_eq!(lines.first().map(|line| line.custom_id.as_str()), Some("a"));
}

#[rstest]
#[case::completed_becomes_cancelled("cancelling", BatchStatus::Completed, BatchStatus::Cancelled)]
#[case::expired_becomes_cancelled("cancelling", BatchStatus::Expired, BatchStatus::Cancelled)]
#[case::in_progress_stays_cancelling(
    "cancelling",
    BatchStatus::InProgress,
    BatchStatus::Cancelling
)]
#[case::finalizing_stays_cancelling("cancelling", BatchStatus::Finalizing, BatchStatus::Cancelling)]
#[case::failed_is_kept("cancelling", BatchStatus::Failed, BatchStatus::Failed)]
#[case::cancelled_is_kept("cancelling", BatchStatus::Cancelled, BatchStatus::Cancelled)]
#[case::cancelling_is_kept("cancelling", BatchStatus::Cancelling, BatchStatus::Cancelling)]
#[case::a_live_batch_keeps_the_request(
    "in_progress",
    BatchStatus::Completed,
    BatchStatus::Completed
)]
#[case::a_completed_batch_keeps_a_cancel(
    "completed",
    BatchStatus::Cancelled,
    BatchStatus::Cancelled
)]
fn cancelling_transition(
    #[case] current: &str,
    #[case] requested: BatchStatus,
    #[case] expected: BatchStatus,
) {
    let fixture = Fixture::new(&[], None, &[], false);
    assert_eq!(fixture.transition(current, requested), expected);
}

#[test]
fn row_error_envelope() {
    let fixture = Fixture::new(&[], None, &[], false);
    let known = fixture.row_error(Some(404), "row failed");
    assert_eq!(known.status_code, 404);
    assert_eq!(
        known.body,
        RowErrorEnvelope {
            error: RowErrorDetail {
                message: "row failed".to_owned(),
                error_type: "RowFailureError".to_owned(),
                param: None,
                code: None,
            },
        }
    );
    let missing = fixture.row_error(None, "row failed");
    assert_eq!(missing.status_code, 500);
    assert_eq!(missing.body.error.param, None);
    assert_eq!(missing.body.error.code, None);
}

#[test]
fn replays_corpus() {
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/executed_batch_input");
    let entries = fs::read_dir(&directory).expect("the corpus directory exists");
    let mut paths: Vec<PathBuf> = entries
        .map(|entry| entry.expect("the corpus entry reads").path())
        .collect();
    paths.sort();
    assert!(paths.len() >= 5, "the corpus holds at least five seeds");
    let decoded: Vec<Result<BatchInputLine, DecodeError>> = paths
        .iter()
        .map(|path| {
            let bytes = fs::read(path).expect("the seed reads");
            decode_executed_batch_input(&bytes, &ApiLimits::default())
        })
        .collect();
    assert!(
        decoded.iter().all(Result::is_ok),
        "a committed seed fails to decode: {decoded:#?}"
    );
}
