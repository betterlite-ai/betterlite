use std::collections::BTreeMap;

use betterlite_auth::user_roles::UserRole;
use rstest::rstest;
use rust_decimal::Decimal;

use super::super::info::info;
use super::super::usage::{budget_window_usage, build_budget_limits_usage, window_max_budget};
use super::support::{
    FakeSource, FakeSpend, Hours, RecordedWindow, caller, context, info_fields, json, no_teams,
    now, row, window,
};

#[rstest]
#[case::relation_fallback(
    r#"{"token":"hash-model","user_id":"owner-1","litellm_budget_table":{"model_max_budget":{"gpt-4":{"max_budget":10,"budget_duration":"1h"}}}}"#,
    "gpt-4"
)]
#[case::row_wins(
    r#"{"token":"hash-model","user_id":"owner-1","model_max_budget":{"gpt-3.5":{"max_budget":5,"budget_duration":"1h"}},"litellm_budget_table":{"model_max_budget":{"gpt-4":{"max_budget":10,"budget_duration":"1h"}}}}"#,
    "gpt-3.5"
)]
#[tokio::test]
async fn model_budget_relation_fallback(#[case] live: &str, #[case] model: &str) {
    let source = FakeSource::default();
    *source.live.lock().unwrap() = Some(row(live));
    let spend = FakeSpend::default();
    spend.model.lock().unwrap().insert(
        String::from("gpt-4"),
        FakeSpend::model_usage(Decimal::new(5, 1)),
    );
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        Some("hash-model"),
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
    assert_eq!(
        *spend.model_hashes.lock().unwrap(),
        [String::from("hash-model")]
    );
    let budgets = spend.model_budgets.lock().unwrap();
    assert_eq!(budgets.len(), 1);
    assert_eq!(
        budgets[0].keys().cloned().collect::<Vec<String>>(),
        [String::from(model)]
    );
    let info = info_fields(&response);
    assert!(info.contains_key("model_max_budget_usage"));
}

#[rstest]
#[case::float(r#"{"max_budget":1.5}"#, Some(Decimal::new(15, 1)))]
#[case::integer(r#"{"max_budget":2}"#, Some(Decimal::from(2_u32)))]
#[case::numeric_string(r#"{"max_budget":"2.5"}"#, Some(Decimal::new(25, 1)))]
#[case::exponent_string(r#"{"max_budget":"1e3"}"#, Some(Decimal::from(1_000_u32)))]
#[case::true_is_one(r#"{"max_budget":true}"#, Some(Decimal::from(1_u32)))]
#[case::false_is_zero(r#"{"max_budget":false}"#, Some(Decimal::ZERO))]
#[case::absent("{}", None)]
#[case::null(r#"{"max_budget":null}"#, None)]
#[case::unparsable(r#"{"max_budget":"abc"}"#, None)]
#[case::list(r#"{"max_budget":[1]}"#, None)]
fn window_budget_coercion(#[case] window_text: &str, #[case] expected: Option<Decimal>) {
    assert_eq!(window_max_budget(&window(window_text)), expected);
}

#[tokio::test]
async fn usage_keeps_float_numbers() {
    let source = FakeSource::default();
    *source.live.lock().unwrap() = Some(row(
        r#"{"token":"hash-model","model_max_budget":{"gpt-4o":{"budget_limit":10,"time_period":"1h"}},"budget_limits":[{"budget_duration":"1h","max_budget":10}]}"#,
    ));
    let spend = FakeSpend::default();
    spend.model.lock().unwrap().insert(
        String::from("gpt-4o"),
        FakeSpend::model_usage(Decimal::ZERO),
    );
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let response = info(
        &source,
        &spend,
        &auth,
        Some("hash-model"),
        &context(&no_teams(), now(), &Hours),
    )
    .await
    .unwrap();
    let fields = info_fields(&response);
    assert_eq!(
        fields.get("model_max_budget_usage"),
        Some(&json(
            r#"{"gpt-4o":{"current_spend":0.0,"budget_limit":10.0,"time_period":"1h"}}"#
        ))
    );
    assert_eq!(
        fields.get("budget_limits_usage"),
        Some(&json(r#"{"1h":{"current_spend":0.0}}"#))
    );
}

#[tokio::test]
async fn window_counter_arguments() {
    let spend = FakeSpend::default();
    spend.windows.lock().unwrap().insert(
        String::from("spend:key:hash-1:window:1h"),
        Decimal::new(15, 1),
    );
    let durations = Hours;
    let usage = budget_window_usage(
        &spend,
        &window(r#"{"budget_duration":"1h","max_budget":5}"#),
        "hash-1",
        now(),
        &durations,
    )
    .await
    .unwrap();
    let (duration, entry) = usage.unwrap();
    assert_eq!(duration, "1h");
    assert_eq!(entry, json(r#"{"current_spend":1.5}"#));
    let requests = spend.requests.lock().unwrap();
    assert_eq!(
        *requests,
        [RecordedWindow {
            counter_key: String::from("spend:key:hash-1:window:1h"),
            fallback_spend: Decimal::ZERO,
            max_budget: Some(Decimal::from(5_u32)),
            entity_id: String::from("hash-1"),
            duration: String::from("1h"),
            started: true,
        }]
    );
}

#[tokio::test]
async fn window_usage_rounding() {
    let spend = FakeSpend::default();
    spend.windows.lock().unwrap().insert(
        String::from("spend:key:hash-1:window:1h"),
        Decimal::new(12_345_678, 7),
    );
    let durations = Hours;
    let usage = build_budget_limits_usage(
        &spend,
        Some(&json(r#"[{"budget_duration":"1h","max_budget":10}]"#)),
        "hash-1",
        now(),
        &durations,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(usage.get("1h"), Some(&json(r#"{"current_spend":1.2346}"#)));
}

#[tokio::test]
async fn window_empty_vs_invalid_duration() {
    let spend = FakeSpend::default();
    let durations = Hours;
    let empty = build_budget_limits_usage(
        &spend,
        Some(&json(
            r#"[{"budget_duration":"","max_budget":1},{"budget_duration":7}]"#,
        )),
        "hash-1",
        now(),
        &durations,
    )
    .await
    .unwrap();
    assert_eq!(empty, Some(BTreeMap::new()));
    assert!(spend.requests.lock().unwrap().is_empty());
    let invalid = build_budget_limits_usage(
        &spend,
        Some(&json(r#"[{"budget_duration":"fortnight","max_budget":1}]"#)),
        "hash-1",
        now(),
        &durations,
    )
    .await
    .unwrap()
    .unwrap();
    assert!(invalid.contains_key("fortnight"));
    let requests = spend.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    assert!(!requests[0].started);
    drop(requests);
}

#[tokio::test]
async fn window_duplicate_duration_last() {
    let spend = FakeSpend::default();
    spend
        .sequence
        .lock()
        .unwrap()
        .extend([Decimal::new(1, 1), Decimal::new(2, 1)]);
    let durations = Hours;
    let usage = build_budget_limits_usage(
        &spend,
        Some(&json(
            r#"[{"budget_duration":"1h","max_budget":1},{"budget_duration":"1h","max_budget":2}]"#,
        )),
        "hash-1",
        now(),
        &durations,
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(usage.get("1h"), Some(&json(r#"{"current_spend":0.2}"#)));
    assert_eq!(spend.requests.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn budget_limits_usage_attached() {
    let source = FakeSource::default();
    *source.live.lock().unwrap() = Some(row(
        r#"{"token":"hash-limits","user_id":"owner-1","budget_limits":[{"budget_duration":"1h","max_budget":10}]}"#,
    ));
    let spend = FakeSpend::default();
    spend.windows.lock().unwrap().insert(
        String::from("spend:key:hash-limits:window:1h"),
        Decimal::new(15, 1),
    );
    let auth = caller(Some(UserRole::ProxyAdmin), Some("sk-admin"), None);
    let durations = Hours;
    let response = info(
        &source,
        &spend,
        &auth,
        Some("hash-limits"),
        &context(&no_teams(), now(), &durations),
    )
    .await
    .unwrap();
    let info = info_fields(&response);
    assert_eq!(
        info.get("budget_limits_usage"),
        Some(&json(r#"{"1h":{"current_spend":1.5}}"#))
    );
}
