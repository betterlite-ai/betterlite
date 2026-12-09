#![cfg(test)]

use std::fs::read;
use std::path::PathBuf;

use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::tool_records::records::{LiteLLMToolTableRow, ToolInputPolicy};
use chrono::{DateTime, NaiveDateTime, TimeZone as _, Utc};
use rstest::rstest;

use crate::tool_reports::days::{log_bounds, parse_day_text, spend_window};
use crate::tool_reports::decode::decode_tool_report;
use crate::tool_reports::error::ToolReportError;
use crate::tool_reports::handlers::{input_policy_filter, policy_options};
use crate::tool_reports::logs::{LogPagination, log_pagination, logs_response};
use crate::tool_reports::payload::ToolRowPayload;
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
            .map(ToolInputPolicy::as_str),
        Some("blocked")
    );
    assert_eq!(
        input_policy_filter(b"input_policy=untrusted")
            .unwrap()
            .map(ToolInputPolicy::as_str),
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
    let both_bounds = pagination_issues(b"page=0&page_size=101");
    assert_eq!(both_bounds.len(), 2);
    assert_eq!(both_bounds[0].kind, "greater_than_equal");
    assert_eq!(both_bounds[0].loc, ["query", "page"]);
    assert_eq!(both_bounds[1].kind, "less_than_equal");
    assert_eq!(both_bounds[1].loc, ["query", "page_size"]);
    let too_small_size = pagination_issues(b"page_size=0");
    assert_eq!(too_small_size[0].kind, "greater_than_equal");
    assert_eq!(
        too_small_size[0].msg,
        "Input should be greater than or equal to 1"
    );
    let not_a_number = pagination_issues(b"page=abc");
    assert_eq!(not_a_number[0].kind, "int_parsing");
    assert_eq!(
        not_a_number[0].msg,
        "Input should be a valid integer, unable to parse string as an integer"
    );
    let overflow = pagination_issues(b"page=9223372036854775808");
    assert_eq!(overflow[0].kind, "int_parsing");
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
    let explicit = spend_window(b"start_date=2026-01-02&end_date=2026-01-31", fixed_now()).unwrap();
    assert_eq!(explicit.start_date, "2026-01-02");
    assert_eq!(explicit.end_date, "2026-01-31");
    let short_start = spend_window(b"start_date=2026-1-2", fixed_now()).unwrap();
    assert_eq!(short_start.start_date, "2026-01-02");
    assert_eq!(short_start.end_date, "2026-06-15");
}

#[test]
fn spend_window_accepts_the_space_before_a_one_digit_day() {
    let spaced_day =
        spend_window(b"start_date=2026-01-%205&end_date=2026-01-09", fixed_now()).unwrap();
    assert_eq!(spaced_day.start_date, "2026-01-05");
    assert_eq!(spaced_day.end_date, "2026-01-09");
}

#[test]
fn spend_window_reads_empty_as_unset() {
    let empty = spend_window(b"start_date=&end_date=", fixed_now()).unwrap();
    assert_eq!(empty.start_date, "2026-05-16");
    assert_eq!(empty.end_date, "2026-06-15");
}

#[test]
fn spend_window_rejects_a_bad_day() {
    let rejected_end = spend_window(b"start_date=bad&end_date=worse", fixed_now()).unwrap_err();
    assert_eq!(
        rejected_end.to_string(),
        "Invalid date format: worse. Expected: 'YYYY-MM-DD'"
    );
    let rejected_start = spend_window(b"start_date=%202026-13-01", fixed_now()).unwrap_err();
    assert_eq!(
        rejected_start.to_string(),
        "Invalid date format:  2026-13-01. Expected: 'YYYY-MM-DD'"
    );
}

#[test]
fn parse_day_text_accepts_strptime_forms() {
    assert!(parse_day_text("2026-01-01").is_some());
    assert!(parse_day_text("2026-01- 5").is_some());
}

#[test]
fn parse_day_text_rejects_other_forms() {
    assert!(parse_day_text("2026-01- 05").is_none());
    assert!(parse_day_text("2026-01- 0").is_none());
    assert!(parse_day_text("0000-01-01").is_none());
    assert!(parse_day_text("2026-13-01").is_none());
    assert!(parse_day_text("2026-01-01T00:00:00").is_none());
    assert!(parse_day_text("2026-001-01").is_none());
}

// strptime's \d is Unicode-aware in %Y and in the second digit of %d, and int() reads those digits.
#[test]
fn parse_day_text_rejects_non_ascii_digits() {
    assert!(parse_day_text("\u{662}\u{660}\u{662}\u{666}-01-05").is_none());
    assert!(parse_day_text("2026-01-1\u{665}").is_none());
    assert_eq!(
        log_bounds(Some("\u{662}\u{660}\u{662}\u{666}-01-05"), None),
        (None, None)
    );
}

#[test]
fn log_bounds_accept_the_space_before_a_one_digit_day() {
    assert_eq!(
        log_bounds(Some("2026-01- 5"), Some("2026-01-09")),
        (
            Some(
                parse_day_text("2026-01-05")
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            ),
            Some(
                parse_day_text("2026-01-09")
                    .unwrap()
                    .and_hms_opt(23, 59, 59)
                    .unwrap()
            ),
        )
    );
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

fn stored_json(stored: &[u8]) -> Option<JsonData> {
    serde_json::from_slice::<JsonData>(stored).ok()
}

fn stored_snippet(stored: &[u8]) -> Option<String> {
    input_snippet_for_tool_log(stored_json(stored).as_ref(), None)
}

fn request_snippet(stored: &[u8]) -> Option<String> {
    input_snippet_for_tool_log(None, stored_json(stored).as_ref())
}

#[test]
fn snippet_prefers_messages_and_falls_back_to_the_request() {
    let messages = stored_json(br#"[{"role":"user","content":"hi"},{"content":2}]"#);
    assert_eq!(
        input_snippet_for_tool_log(messages.as_ref(), None).as_deref(),
        Some("hi 2")
    );
    assert_eq!(
        request_snippet(br#"{"messages":[{"content":"from request"}]}"#).as_deref(),
        Some("from request")
    );
    assert_eq!(
        request_snippet(br#"{"messages":null,"body":{"messages":[{"content":"from body"}]}}"#)
            .as_deref(),
        Some("from body")
    );
    assert_eq!(
        request_snippet(br#""{\"body\": {\"messages\": [{\"content\": \"nested\"}]}}""#).as_deref(),
        Some("nested")
    );
}

#[test]
fn snippet_renders_scalars_and_rejects_empty_values() {
    assert_eq!(
        stored_snippet(br#""not json""#).as_deref(),
        Some("not json")
    );
    assert_eq!(stored_snippet(b"false").as_deref(), Some("false"));
    assert_eq!(stored_snippet(b"0").as_deref(), Some("0"));
    assert_eq!(stored_snippet(br#""""#), None);
    assert_eq!(stored_snippet(b"null"), None);
    assert_eq!(request_snippet(b"\"{}\""), None);
    let null_messages = stored_json(b"null");
    assert_eq!(
        input_snippet_for_tool_log(null_messages.as_ref(), None),
        None
    );
}

#[test]
fn snippet_truncates_by_unicode_characters_only_when_longer() {
    let exactly_200 = "\u{e9}".repeat(200);
    let twenty_one = format!("\"{}\"", "\u{e9}".repeat(201));
    let long = stored_json(twenty_one.as_bytes());
    let snippet = input_snippet_for_tool_log(long.as_ref(), None).expect("a snippet");
    assert_eq!(snippet.chars().count(), 203);
    assert!(snippet.ends_with("..."));
    let short = format!("\"{exactly_200}\"");
    let exact = stored_json(short.as_bytes());
    assert_eq!(
        input_snippet_for_tool_log(exact.as_ref(), None),
        Some(exactly_200)
    );
}

fn ten_am() -> NaiveDateTime {
    parse_day_text("2026-01-02")
        .unwrap()
        .and_hms_opt(10, 0, 0)
        .unwrap()
}

fn index_row(request_id: &str, start_time: NaiveDateTime) -> IndexRow {
    IndexRow {
        request_id: String::from(request_id),
        start_time,
    }
}

fn spent_row(request_id: &str, start_time: NaiveDateTime) -> SpendLogRow {
    SpendLogRow {
        request_id: String::from(request_id),
        start_time,
        model: String::new(),
        spend: decimal_money("2").unwrap(),
        total_tokens: 3,
        messages: stored_json(br#"[{"content":"hi"}]"#),
        proxy_server_request: None,
    }
}

#[test]
fn logs_response_skips_missing_spend_logs_but_keeps_the_total() {
    let start = ten_am();
    let index_rows = vec![index_row("r2", start), index_row("r1", start)];
    let spend_logs = vec![spent_row("r2", start)];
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
    assert_eq!(response.logs[0].timestamp, "2026-01-02T10:00:00+00:00");
}

// pydantic writes a UTC datetime with Z, an aware input in UTC keeps its instant, and microseconds take six digits.
#[test]
fn tool_rows_write_pydantic_json_datetimes() {
    let row: LiteLLMToolTableRow = serde_json::from_str(
        r#"{"tool_id":"tool-1","tool_name":"get_weather","last_used_at":null,"created_at":"2026-01-01T00:00:00+00:00","updated_at":"2026-01-01T00:00:00.123456"}"#,
    )
    .unwrap();
    let payload = ToolRowPayload::from(row);
    assert_eq!(payload.created_at.as_deref(), Some("2026-01-01T00:00:00Z"));
    assert_eq!(
        payload.updated_at.as_deref(),
        Some("2026-01-01T00:00:00.123456Z")
    );
    assert_eq!(payload.last_used_at, None);
}

#[test]
fn decimal_money_keeps_a_json_float_scale() {
    assert_eq!(decimal_money("2").unwrap().to_string(), "2.0");
    assert_eq!(decimal_money("0.3").unwrap().to_string(), "0.3");
    assert_eq!(
        decimal_money("1e+20").unwrap().to_string(),
        "100000000000000000000.0"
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
