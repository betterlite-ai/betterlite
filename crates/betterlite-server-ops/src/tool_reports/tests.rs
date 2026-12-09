#![cfg(test)]

use std::fs::read;
use std::path::PathBuf;

use chrono::{DateTime, TimeZone as _, Utc};
use rstest::rstest;

use crate::tool_reports::days::{log_bounds, parse_day_text, spend_window};
use crate::tool_reports::decode::{decode_stored_snippet, decode_tool_report};
use crate::tool_reports::error::ToolReportError;
use crate::tool_reports::handlers::{input_policy_filter, policy_options};
use crate::tool_reports::logs::{LogPagination, log_pagination, logs_response};
use crate::tool_reports::rows::{IndexRow, SpendLogRow, decimal_money};
use crate::tool_reports::snippet::input_snippet_for_tool_log;

mod router;

fn fixed_now() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 6, 15, 12, 0, 0).unwrap()
}

#[test]
fn options_are_the_static_policy_lists() {
    let options = policy_options();
    let values: Vec<&str> = options
        .input_policies
        .iter()
        .map(|option| option.value.as_str())
        .collect();
    assert_eq!(values, vec!["untrusted", "trusted", "blocked"]);
    assert_eq!(options.input_policies[0].label, "Untrusted");
    assert!(
        options.input_policies[1]
            .description
            .contains("trusted input")
    );
    assert_eq!(options.output_policies.len(), 2);
    assert_eq!(options.output_policies[1].value, "trusted");
    assert!(
        options.output_policies[0]
            .description
            .contains("prompt injection")
    );
}

#[test]
fn input_policy_filter_reads_the_literal_values() {
    assert!(input_policy_filter(b"").unwrap().is_none());
    assert_eq!(
        input_policy_filter(b"input_policy=trusted&input_policy=blocked")
            .unwrap()
            .map(|policy| policy.as_str()),
        Some("blocked")
    );
    assert_eq!(
        input_policy_filter(b"input_policy=untrusted")
            .unwrap()
            .map(|policy| policy.as_str()),
        Some("untrusted")
    );
    let issues = match input_policy_filter(b"input_policy=dual_llm") {
        Err(ToolReportError::Validation { issues }) => issues.0,
        Ok(_) => panic!("a rejected literal"),
        Err(other) => panic!("{other}"),
    };
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, "literal_error");
    assert_eq!(issues[0].loc, ["query", "input_policy"]);
    assert_eq!(
        issues[0].msg,
        "Input should be 'trusted', 'untrusted' or 'blocked'"
    );
    drop(input_policy_filter(b"input_policy=").unwrap_err());
}

#[test]
fn log_pagination_applies_defaults_and_bounds() {
    assert_eq!(
        log_pagination(b"").unwrap(),
        LogPagination {
            page: 1,
            page_size: 50
        }
    );
    assert_eq!(
        log_pagination(b"page=%2B2&page_size=100").unwrap(),
        LogPagination {
            page: 2,
            page_size: 100
        }
    );
    let issues = pagination_issues(b"page=0&page_size=101");
    assert_eq!(issues.len(), 2);
    assert_eq!(issues[0].kind, "greater_than_equal");
    assert_eq!(issues[0].loc, ["query", "page"]);
    assert_eq!(issues[1].kind, "less_than_equal");
    assert_eq!(issues[1].loc, ["query", "page_size"]);
    let issues = pagination_issues(b"page_size=0");
    assert_eq!(issues[0].kind, "greater_than_equal");
    assert_eq!(issues[0].msg, "Input should be greater than or equal to 1");
    let issues = pagination_issues(b"page=abc");
    assert_eq!(issues[0].kind, "int_parsing");
    assert_eq!(
        issues[0].msg,
        "Input should be a valid integer, unable to parse string as an integer"
    );
    let issues = pagination_issues(b"page=9223372036854775808");
    assert_eq!(issues[0].kind, "int_parsing");
}

fn pagination_issues(raw: &[u8]) -> Vec<ValidationIssueWire> {
    match log_pagination(raw) {
        Err(ToolReportError::Validation { issues }) => issues
            .0
            .into_iter()
            .map(|issue| ValidationIssueWire {
                kind: issue.kind.to_owned(),
                loc: issue.loc.map(str::to_owned).to_vec(),
                msg: issue.msg,
            })
            .collect(),
        Ok(_) => panic!("a rejected pagination"),
        Err(other) => panic!("{other}"),
    }
}

struct ValidationIssueWire {
    kind: String,
    loc: Vec<String>,
    msg: String,
}

#[test]
fn spend_window_parses_the_end_before_the_start() {
    let window = spend_window(b"start_date=2026-01-02&end_date=2026-01-31", fixed_now()).unwrap();
    assert_eq!(window.start_date, "2026-01-02");
    assert_eq!(window.end_date, "2026-01-31");
    let window = spend_window(b"start_date=2026-1-2", fixed_now()).unwrap();
    assert_eq!(window.start_date, "2026-01-02");
    assert_eq!(window.end_date, "2026-06-15");
    let window = spend_window(b"start_date=&end_date=", fixed_now()).unwrap();
    assert_eq!(window.start_date, "2026-05-16");
    assert_eq!(window.end_date, "2026-06-15");
    let rejected = spend_window(b"start_date=bad&end_date=worse", fixed_now()).unwrap_err();
    assert_eq!(
        rejected.to_string(),
        "Invalid date format: worse. Expected: 'YYYY-MM-DD'"
    );
    let rejected = spend_window(b"start_date=%202026-13-01", fixed_now()).unwrap_err();
    assert_eq!(
        rejected.to_string(),
        "Invalid date format:  2026-13-01. Expected: 'YYYY-MM-DD'"
    );
    assert!(parse_day_text("2026-01-01").is_some());
    assert!(parse_day_text("0000-01-01").is_none());
    assert!(parse_day_text("2026-13-01").is_none());
    assert!(parse_day_text("2026-01-01T00:00:00").is_none());
    assert!(parse_day_text("2026-001-01").is_none());
}

// strptime("%Y") reads exactly four year digits, so a short or long numeric year is not a date.
#[test]
fn parse_day_text_requires_a_four_digit_year() {
    assert!(parse_day_text("26-01-01").is_none());
    assert!(parse_day_text("026-01-01").is_none());
    assert!(parse_day_text("20260-01-01").is_none());
}

#[test]
fn log_bounds_ignore_dates_that_do_not_parse() {
    assert_eq!(
        log_bounds(Some("bad"), Some("2026-01-31")),
        (
            None,
            Some(
                parse_day_text("2026-01-31")
                    .unwrap()
                    .and_hms_opt(23, 59, 59)
                    .unwrap()
            )
        )
    );
    assert_eq!(log_bounds(None, None), (None, None));
}

#[test]
fn snippet_prefers_messages_and_falls_back_to_the_request() {
    let messages = decode_stored_snippet(br#"[{"role":"user","content":"hi"},{"content":2}]"#);
    assert_eq!(
        input_snippet_for_tool_log(messages.as_ref(), None).as_deref(),
        Some("hi 2")
    );
    assert_eq!(
        input_snippet_for_tool_log(
            None,
            decode_stored_snippet(br#"{"messages":[{"content":"from request"}]}"#).as_ref()
        )
        .as_deref(),
        Some("from request")
    );
    assert_eq!(
        input_snippet_for_tool_log(
            None,
            decode_stored_snippet(
                br#"{"messages":null,"body":{"messages":[{"content":"from body"}]}}"#
            )
            .as_ref()
        )
        .as_deref(),
        Some("from body")
    );
    assert_eq!(
        input_snippet_for_tool_log(
            None,
            decode_stored_snippet(br#""{\"body\": {\"messages\": [{\"content\": \"nested\"}]}}""#)
                .as_ref()
        )
        .as_deref(),
        Some("nested")
    );
    assert_eq!(
        input_snippet_for_tool_log(None, decode_stored_snippet(br#""not json""#).as_ref())
            .as_deref(),
        Some("not json")
    );
    assert_eq!(
        input_snippet_for_tool_log(None, decode_stored_snippet(b"false").as_ref()).as_deref(),
        Some("false")
    );
    assert_eq!(
        input_snippet_for_tool_log(None, decode_stored_snippet(b"0").as_ref()).as_deref(),
        Some("0")
    );
    assert_eq!(
        input_snippet_for_tool_log(None, decode_stored_snippet(br#""""#).as_ref()),
        None
    );
    assert_eq!(
        input_snippet_for_tool_log(decode_stored_snippet(b"null").as_ref(), None),
        None
    );
    assert_eq!(
        input_snippet_for_tool_log(decode_stored_snippet(b"\"{}\"").as_ref(), None),
        None
    );
}

#[test]
fn snippet_truncates_by_unicode_characters_only_when_longer() {
    let exactly_200 = "é".repeat(200);
    let twenty_one = format!("\"{}\"", "é".repeat(201));
    let long = decode_stored_snippet(twenty_one.as_bytes());
    let snippet = input_snippet_for_tool_log(long.as_ref(), None).expect("a snippet");
    assert_eq!(snippet.chars().count(), 203);
    assert!(snippet.ends_with("..."));
    let short = format!("\"{exactly_200}\"");
    let exact = decode_stored_snippet(short.as_bytes());
    assert_eq!(
        input_snippet_for_tool_log(exact.as_ref(), None),
        Some(exactly_200)
    );
}

#[test]
fn logs_response_skips_missing_spend_logs_but_keeps_the_total() {
    let start = parse_day_text("2026-01-02")
        .unwrap()
        .and_hms_opt(10, 0, 0)
        .unwrap();
    let index_rows = vec![
        IndexRow {
            request_id: String::from("r2"),
            start_time: start,
        },
        IndexRow {
            request_id: String::from("r1"),
            start_time: start,
        },
    ];
    let spend_logs = vec![SpendLogRow {
        request_id: String::from("r2"),
        start_time: start,
        model: String::new(),
        spend: decimal_money("2").unwrap(),
        total_tokens: 3,
        messages: decode_stored_snippet(br#"[{"content":"hi"}]"#),
        proxy_server_request: None,
    }];
    let response = logs_response(
        &index_rows,
        &spend_logs,
        3,
        LogPagination {
            page: 1,
            page_size: 2,
        },
    );
    assert_eq!(response.total, 3);
    assert_eq!(response.page, 1);
    assert_eq!(response.page_size, 2);
    assert_eq!(response.logs.len(), 1);
    assert_eq!(response.logs[0].id, "r2");
    assert_eq!(response.logs[0].model, None);
    assert_eq!(response.logs[0].total_tokens, Some(3));
    assert_eq!(response.logs[0].input_snippet.as_deref(), Some("hi"));
    assert_eq!(response.logs[0].timestamp, "2026-01-02T10:00:00");
}

#[test]
fn decimal_money_keeps_a_json_float_scale() {
    assert_eq!(decimal_money("2").unwrap().to_string(), "2.0");
    assert_eq!(decimal_money("0.3").unwrap().to_string(), "0.3");
    assert_eq!(
        decimal_money("1e+20").unwrap().to_string(),
        "100000000000000000000"
    );
    assert!(decimal_money("NaN").is_none());
    assert_eq!(decimal_money("-0").unwrap().to_string(), "0.0");
}

#[test]
fn decode_tool_report_reads_both_kinds_of_bytes() {
    let decoded = decode_tool_report(b"start_date=2026-01-01&numbers=1");
    assert_eq!(
        decoded
            .query
            .last_value
            .get("start_date")
            .map(String::as_str),
        Some("2026-01-01")
    );
    assert_eq!(
        decoded.query.pairs,
        vec![
            (String::from("start_date"), String::from("2026-01-01")),
            (String::from("numbers"), String::from("1")),
        ]
    );
    let quoted = decode_tool_report(br#"{"messages":[]}"#);
    assert!(quoted.snippet.is_some());
    let not_json = decode_tool_report(b"a=%ZZ&b");
    assert!(not_json.snippet.is_none());
}

#[rstest]
fn replays_the_tool_report_corpus(#[files("fuzz/corpus/tool_report/*")] path: PathBuf) {
    let bytes = read(path).expect("a corpus file");
    drop(decode_tool_report(&bytes));
}
