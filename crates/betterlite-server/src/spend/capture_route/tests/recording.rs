use std::collections::BTreeMap;

use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use betterlite_provider::billing::{
    BillingHttpGet as _, BillingHttpRequest, BillingHttpResponse, fetch_openai_daily_costs,
};
use chrono::NaiveDate;
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;

use super::super::recording::RecordingBilling;

fn request() -> BillingHttpRequest {
    let mut headers = HeaderMap::new();
    headers.insert(AUTHORIZATION, "Bearer oracle-admin".parse().unwrap());
    BillingHttpRequest {
        url: "https://api.openai.com/v1/organization/costs",
        query: vec![
            ("start_time".to_owned(), "86400".to_owned()),
            ("end_time".to_owned(), "172800".to_owned()),
            ("bucket_width".to_owned(), "1d".to_owned()),
            ("limit".to_owned(), "180".to_owned()),
        ],
        headers,
    }
}

async fn reply(mode: &str, input: BillingHttpRequest) -> BillingHttpResponse {
    let environment = BTreeMap::from([("CAPTURE_BILLING_FIXTURE".to_owned(), mode.to_owned())]);
    let billing = RecordingBilling::select(&environment).unwrap();
    billing.get_billing(input).await.unwrap()
}

#[tokio::test]
async fn billing_selector_never_forwards_unrecognized_or_invalid_requests() {
    assert!(RecordingBilling::select(&BTreeMap::new()).is_none());
    assert_eq!(reply("unknown", request()).await.status, 599);
    let mut wrong_url = request();
    wrong_url.url = "https://example.invalid";
    assert_eq!(reply("success", wrong_url).await.status, 599);
    let mut wrong_key = request();
    wrong_key
        .headers
        .insert(AUTHORIZATION, "Bearer wrong".parse().unwrap());
    assert_eq!(reply("success", wrong_key).await.status, 599);
    let mut absent_key = request();
    absent_key.headers.clear();
    assert_eq!(reply("zero_bill", absent_key).await.status, 599);
    let mut unexpected_project = request();
    unexpected_project
        .query
        .push(("project_ids[]".to_owned(), "other".to_owned()));
    assert_eq!(
        reply("provider_failure", unexpected_project).await.status,
        599
    );
    let mut next_page = request();
    next_page.query.push(("page".to_owned(), "2".to_owned()));
    assert_eq!(reply("success", next_page).await.status, 599);
    let mut empty_window = request();
    "86400".clone_into(&mut empty_window.query[1].1);
    assert_eq!(reply("success", empty_window).await.status, 599);
}

#[rstest]
#[case::width(2, "1h", 599)]
#[case::limit(3, "181", 599)]
#[case::not_a_number(0, "day", 599)]
#[case::reversed(1, "0", 599)]
#[case::partial_day(1, "172801", 599)]
#[case::last_allowed_day(1, "15638400", 200)]
#[case::too_long(1, "15724800", 599)]
#[tokio::test]
async fn billing_window_checks(#[case] index: usize, #[case] value: &str, #[case] status: u16) {
    let mut input = request();
    value.clone_into(&mut input.query[index].1);
    assert_eq!(reply("success", input).await.status, status);
}

#[tokio::test]
async fn recorded_bill_matches_the_two_days_and_other_fixture_modes() {
    let environment =
        BTreeMap::from([("CAPTURE_BILLING_FIXTURE".to_owned(), "success".to_owned())]);
    let billing = RecordingBilling::select(&environment).unwrap();
    let amounts = fetch_openai_daily_costs(
        NaiveDate::from_ymd_opt(2026, 9, 17).unwrap(),
        NaiveDate::from_ymd_opt(2026, 9, 18).unwrap(),
        &SecretString::from("oracle-admin"),
        &["proj-alpha".to_owned(), "proj-beta".to_owned()],
        &billing,
    )
    .await
    .unwrap();
    assert_eq!(amounts.len(), 2);
    assert_eq!(amounts["2026-09-17"], Decimal::from(10_i32));
    assert_eq!(amounts["2026-09-18"], Decimal::from(5_i32));
    let recorded = billing.last_query.lock().unwrap().clone();
    assert_eq!(recorded.len(), 6);
    assert_eq!(
        recorded[4],
        ("project_ids[]".to_owned(), "proj-alpha".to_owned())
    );
    assert_eq!(
        recorded[5],
        ("project_ids[]".to_owned(), "proj-beta".to_owned())
    );
    let zero = reply("zero_bill", request()).await;
    assert_eq!(zero.status, 200);
    assert_eq!(zero.body.as_slice(), br#"{"data":[]}"#);
    let failure = reply("provider_failure", request()).await;
    assert_eq!(failure.status, 500);
    assert_eq!(failure.body.as_slice(), b"billing unavailable");
}
