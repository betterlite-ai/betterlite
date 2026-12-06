use rstest::rstest;
use rust_decimal::Decimal;

use crate::spend::activity::aggregate::{
    AggregateError, ProviderSpendError, activity_report, model_reports, provider_spending,
};
use crate::spend::activity::query::decode_activity_query;
use crate::spend::activity::rows::{ActivityRow, ModelReport, ProviderSpendRow};

use super::support::{decimal, deployments, midnight, model_row, spend_row};

#[rstest]
#[case::the_last_value_wins(b"start_date=a&start_date=b", Some("b"), None)]
#[case::values_are_percent_decoded(
    b"start_date=2024%2D01%2D01&end_date=2024-01-31",
    Some("2024-01-01"),
    Some("2024-01-31")
)]
#[case::a_plus_is_a_space(b"start_date=2024+01+01&end_date=", Some("2024 01 01"), Some(""))]
#[case::other_parameters_are_ignored(b"api_key=sk-x&limit=5", None, None)]
#[case::an_empty_body_has_no_dates(b"", None, None)]
#[case::a_malformed_escape_is_kept_lossily(b"start_date=%zz", Some("%zz"), None)]
fn decode_activity_query_reads_the_two_dates(
    #[case] raw: &[u8],
    #[case] start: Option<&str>,
    #[case] end: Option<&str>,
) {
    let query = decode_activity_query(raw);
    assert_eq!(query.start_date.as_deref(), start);
    assert_eq!(query.end_date.as_deref(), end);
}

#[test]
fn labels_are_english_abbreviations_with_zero_padded_days() {
    let rows = vec![
        ActivityRow {
            date: midnight(1, 5),
            api_requests: 1,
            total_tokens: 1,
        },
        ActivityRow {
            date: midnight(12, 9),
            api_requests: 1,
            total_tokens: 1,
        },
    ];
    let report = activity_report(&rows).unwrap();
    let labels: Vec<&str> = report
        .daily_data
        .iter()
        .map(|entry| entry.date.as_str())
        .collect();
    assert_eq!(labels, vec!["Dec 09", "Jan 05"]);
}

#[test]
fn model_reports_merge_the_null_group_and_sort_each_days_labels() {
    let rows = vec![
        model_row(None, midnight(2, 1), 3, 30),
        model_row(Some("gpt"), midnight(3, 1), 1, 10),
        model_row(Some("gpt"), midnight(1, 1), 2, 20),
        model_row(None, midnight(1, 2), 1, 5),
    ];
    let reports = model_reports(&rows).unwrap();
    let named: Vec<(&Option<String>, Vec<&str>)> = reports
        .iter()
        .map(|report: &ModelReport| {
            (
                &report.model,
                report
                    .daily_data
                    .iter()
                    .map(|entry| entry.date.as_str())
                    .collect(),
            )
        })
        .collect();
    assert_eq!(
        named,
        vec![
            (&None, vec!["Feb 01", "Jan 02"]),
            (&Some(String::from("gpt")), vec!["Jan 01", "Mar 01"]),
        ]
    );
    assert_eq!(
        (reports[0].sum_api_requests, reports[0].sum_total_tokens),
        (4, 35)
    );
}

#[test]
fn provider_spending_skips_unresolved_rows_and_keeps_first_contribution_order() {
    let rows = vec![
        spend_row("m1", "1.5"),
        spend_row("m2", "2.25"),
        spend_row("m1", "0.25"),
        spend_row("gone", "9.99"),
    ];
    let lookup = deployments(&[("m1", "zeta"), ("m2", "alpha")]);
    let spending = provider_spending(&rows, Some(&*lookup)).unwrap();
    let named: Vec<(&str, Decimal)> = spending
        .iter()
        .map(|entry| (entry.provider.as_str(), entry.spend))
        .collect();
    assert_eq!(
        named,
        vec![("zeta", decimal("1.75")), ("alpha", decimal("2.25"))]
    );
}

#[test]
fn provider_spending_without_a_router_answers_nothing() {
    let rows: Vec<ProviderSpendRow> = vec![spend_row("m1", "1")];
    assert!(provider_spending(&rows, None).unwrap().is_empty());
}

#[test]
fn activity_report_fails_when_a_sum_overflows() {
    let rows = vec![
        ActivityRow {
            date: midnight(1, 1),
            api_requests: i64::MAX,
            total_tokens: 1,
        },
        ActivityRow {
            date: midnight(1, 2),
            api_requests: 1,
            total_tokens: 1,
        },
    ];
    assert!(matches!(
        activity_report(&rows),
        Err(AggregateError::RequestOverflow)
    ));
}

#[test]
fn model_reports_fail_when_a_group_sum_overflows() {
    let rows = vec![
        model_row(Some("gpt"), midnight(1, 1), 1, i64::MAX),
        model_row(Some("gpt"), midnight(1, 2), 1, 1),
    ];
    assert!(matches!(
        model_reports(&rows),
        Err(AggregateError::TokenOverflow)
    ));
}

#[test]
fn provider_spending_fails_when_the_decimal_sum_overflows() {
    let largest = Decimal::MAX.to_string();
    let rows = vec![spend_row("m1", &largest), spend_row("m1", "1")];
    let lookup = deployments(&[("m1", "zeta")]);
    assert!(matches!(
        provider_spending(&rows, Some(&*lookup)),
        Err(ProviderSpendError::SpendOverflow)
    ));
}
