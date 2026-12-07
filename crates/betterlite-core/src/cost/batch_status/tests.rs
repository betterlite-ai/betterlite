#![cfg(test)]

use rstest::rstest;

use super::{BatchCostStatus, RequestCounts, batch_cost_is_final};

fn status<'batch>(
    value: &'batch str,
    output_file_id: Option<&'batch str>,
    counts: Option<(i64, i64)>,
) -> BatchCostStatus<'batch> {
    BatchCostStatus {
        status: value,
        output_file_id,
        request_counts: counts.map(|(total, completed)| RequestCounts { total, completed }),
    }
}

#[rstest]
#[case::validating("validating")]
#[case::in_progress("in_progress")]
#[case::finalizing("finalizing")]
#[case::cancelling("cancelling")]
#[case::unknown("settled")]
#[case::case_sensitive("Completed")]
fn nonterminal_statuses_are_not_final(#[case] value: &str) {
    assert!(!batch_cost_is_final(status(value, None, None)));
}

#[rstest]
#[case::failed("failed")]
#[case::cancelled("cancelled")]
#[case::expired("expired")]
fn failed_terminal_statuses_are_final(#[case] value: &str) {
    assert!(batch_cost_is_final(status(value, None, None)));
}

#[rstest]
#[case::completed("completed")]
#[case::complete("complete")]
fn completed_with_an_output_file_is_final(#[case] value: &str) {
    assert!(batch_cost_is_final(status(value, Some("file-1"), None)));
    assert!(batch_cost_is_final(status(value, Some(""), None)));
}

#[rstest]
#[case::missing_counts("completed", None)]
#[case::zero_total("completed", Some((0, 0)))]
#[case::one_completed("completed", Some((1, 1)))]
#[case::partial("complete", Some((2, 1)))]
#[case::negative_completed("completed", Some((1, -1)))]
fn completed_without_an_output_file_needs_every_count_failed(
    #[case] value: &str,
    #[case] counts: Option<(i64, i64)>,
) {
    assert!(!batch_cost_is_final(status(value, None, counts)));
}

#[rstest]
#[case::single("completed", (1, 0))]
#[case::several("complete", (3, 0))]
fn completed_with_all_requests_failed_is_final(#[case] value: &str, #[case] counts: (i64, i64)) {
    assert!(batch_cost_is_final(status(value, None, Some(counts))));
}
