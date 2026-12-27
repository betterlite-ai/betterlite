#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::header::AUTHORIZATION;
use axum::http::{Method, StatusCode};
use betterlite_auth::auth_identity::records::{
    CredentialRef, NetworkContext, Principal, SourceKey,
};
use betterlite_auth::auth_identity::roles::{AuthMethod, PrincipalType};
use betterlite_models::capture_rate::settings::SpendCaptureProvider;
use betterlite_models::decisions::Json;
use betterlite_provider::billing::{
    BillingHttpGet, BillingHttpRequest, BillingHttpResponse, BillingTransportError,
};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use chrono::{Days, NaiveDate};
use rstest::rstest;
use rust_decimal::Decimal;
use secrecy::SecretString;
use tower::ServiceExt as _;

use super::handler::{CaptureKey, CaptureRateHandle};
use super::query::decode_capture_query;
use crate::auth::auth_identity::AuthContext;
use crate::auth::auth_key_lookup::tests::{caller_through_key_stage, master_caller};
use crate::spend::capture_rate::credentials::BillingCredentialError;
use crate::spend::capture_rate::store::{
    CapturedSpendError, CapturedSpendRequest, CapturedSpendSource,
};

mod corpus;
mod mount;
#[cfg(debug_assertions)]
mod recording;

struct FakeSpend {
    days: BTreeMap<String, Decimal>,
    requests: Mutex<Vec<(NaiveDate, NaiveDate)>>,
}

impl FakeSpend {
    fn new(days: BTreeMap<String, Decimal>) -> Self {
        Self {
            days,
            requests: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl CapturedSpendSource for FakeSpend {
    async fn captured_by_day(
        &self,
        request: &CapturedSpendRequest<'_>,
    ) -> Result<BTreeMap<String, Decimal>, CapturedSpendError> {
        self.requests
            .lock()
            .unwrap()
            .push((request.start_date, request.end_date));
        Ok(self.days.clone())
    }
}

struct FakeBilling {
    status: u16,
    body: Vec<u8>,
    requests: Mutex<Vec<BillingHttpRequest>>,
}

impl FakeBilling {
    fn ok(body: String) -> Self {
        Self {
            status: 200,
            body: body.into_bytes(),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn status(status: u16, body: &str) -> Self {
        Self {
            status,
            body: body.as_bytes().to_vec(),
            requests: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl BillingHttpGet for FakeBilling {
    async fn get_billing(
        &self,
        request: BillingHttpRequest,
    ) -> Result<BillingHttpResponse, BillingTransportError> {
        self.requests.lock().unwrap().push(request);
        Ok(BillingHttpResponse {
            status: self.status,
            body: self.body.clone(),
        })
    }
}

struct FakeCredentials {
    key: Option<String>,
    failures: bool,
}

impl FakeCredentials {
    fn with_key(key: &str) -> Self {
        Self {
            key: Some(key.to_owned()),
            failures: false,
        }
    }

    fn missing() -> Self {
        Self {
            key: None,
            failures: false,
        }
    }
}

#[async_trait]
impl CaptureKey for FakeCredentials {
    async fn admin_key(&self) -> Result<Option<SecretString>, BillingCredentialError> {
        if self.failures {
            return Err(BillingCredentialError::Lookup(
                SecretLookupError::UnsupportedOidcProvider,
            ));
        }
        Ok(self.key.as_ref().map(|key| SecretString::from(key.clone())))
    }
}

fn admin() -> Principal {
    master_caller().principal
}

fn non_admin() -> Principal {
    Principal {
        principal_type: PrincipalType::Human,
        subject: "virtual-key".to_owned(),
        issuer: None,
        audience: Vec::new(),
        user: None,
        organization: None,
        teams: Vec::new(),
        project: None,
        end_user: None,
        roles: Vec::new(),
        scopes: Vec::new(),
        auth_method: AuthMethod::ApiKey,
        credential_ref: CredentialRef::default(),
        network: NetworkContext::default(),
        source_key: SourceKey(None),
    }
}

struct Harness {
    spend: Option<Arc<FakeSpend>>,
    billing: Arc<FakeBilling>,
    credentials: Arc<FakeCredentials>,
}

fn handle(harness: &Harness) -> CaptureRateHandle {
    let spend = harness
        .spend
        .as_ref()
        .map(|fake| -> Arc<dyn CapturedSpendSource> { Arc::<FakeSpend>::clone(fake) });
    let http_get: Arc<dyn BillingHttpGet> = Arc::<FakeBilling>::clone(&harness.billing);
    let credentials: Arc<dyn CaptureKey> = Arc::<FakeCredentials>::clone(&harness.credentials);
    CaptureRateHandle {
        spend,
        http_get,
        credentials,
    }
}

struct Reply {
    status: StatusCode,
    body: String,
}

async fn call(harness: &Harness, caller: Option<Principal>, query: &str) -> Reply {
    let mut request = Request::builder()
        .method(Method::GET)
        .uri(format!("/spend/capture_rate?{query}"))
        .body(Body::empty())
        .unwrap();
    if let Some(principal) = caller {
        request.extensions_mut().insert(AuthContext { principal });
    }
    let response = super::routes(handle(harness))
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    Reply {
        status,
        body: String::from_utf8(bytes.to_vec()).unwrap(),
    }
}

fn window(start: &str, end: &str) -> String {
    format!("start_date={start}&end_date={end}")
}

fn billing_page(days: &[(&str, &str)]) -> String {
    let buckets: Vec<String> = days
        .iter()
        .map(|(date, amount)| {
            let start = NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .unwrap()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp();
            format!(
                r#"{{"start_time":{start},"results":[{{"amount":{{"value":{amount},"currency":"usd"}}}}]}}"#
            )
        })
        .collect();
    format!(r#"{{"data":[{}]}}"#, buckets.join(","))
}

fn decimal(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn empty_harness(billing: FakeBilling, credentials: FakeCredentials) -> Harness {
    Harness {
        spend: Some(Arc::new(FakeSpend::new(BTreeMap::new()))),
        billing: Arc::new(billing),
        credentials: Arc::new(credentials),
    }
}

fn issue(kind: &str, name: &str, msg: &str) -> String {
    format!(r#"{{"type":"{kind}","loc":["query","{name}"],"msg":"{msg}"}}"#)
}

#[tokio::test]
async fn a_request_without_an_identity_answers_401() {
    let harness = empty_harness(
        FakeBilling::ok(String::from(r#"{"data":[]}"#)),
        FakeCredentials::with_key("admin"),
    );
    let reply = call(&harness, None, &window("2026-09-17", "2026-09-18")).await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
    assert!(harness.billing.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_missing_identity_answers_401_before_decoding_the_query() {
    let harness = empty_harness(
        FakeBilling::ok(String::from(r#"{"data":[]}"#)),
        FakeCredentials::with_key("admin"),
    );
    let reply = call(&harness, None, "threshold=not-a-number").await;
    assert_eq!(reply.status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn missing_dates_answer_422_before_the_admin_check() {
    let harness = empty_harness(
        FakeBilling::ok(String::from(r#"{"data":[]}"#)),
        FakeCredentials::with_key("admin"),
    );
    let reply = call(&harness, Some(non_admin()), "").await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        format!(
            r#"{{"detail":[{},{}]}}"#,
            issue("missing", "start_date", "Field required"),
            issue("missing", "end_date", "Field required")
        )
    );
}

#[tokio::test]
async fn every_invalid_parameter_is_reported_in_declaration_order() {
    let harness = empty_harness(
        FakeBilling::ok(String::from(r#"{"data":[]}"#)),
        FakeCredentials::with_key("admin"),
    );
    let reply = call(
        &harness,
        Some(admin()),
        "start_date=17/09/2026&end_date=2026-09-18&provider=anthropic&threshold=abc",
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        format!(
            r#"{{"detail":[{},{},{}]}}"#,
            issue(
                "date_from_datetime_parsing",
                "start_date",
                "Input should be a valid date or datetime, invalid character in year"
            ),
            issue("literal_error", "provider", "Input should be 'openai'"),
            issue(
                "float_parsing",
                "threshold",
                "Input should be a valid number, unable to parse string as a number"
            )
        )
    );
}

#[tokio::test]
async fn invalid_calendar_dates_report_year_and_day_errors_before_billing() {
    let harness = empty_harness(
        FakeBilling::ok(String::from(r#"{"data":[]}"#)),
        FakeCredentials::with_key("admin"),
    );
    let query = include_str!("tests/fixtures/calendar-limits.txt").trim_end();
    let reply = call(&harness, Some(admin()), query).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let year = issue(
        "date_parsing",
        "start_date",
        "Input should be a valid date in the format YYYY-MM-DD, year 0 is out of range",
    );
    let day = issue(
        "date_from_datetime_parsing",
        "end_date",
        "Input should be a valid date or datetime, day value is outside expected range",
    );
    assert_eq!(reply.body, format!(r#"{{"detail":[{year},{day}]}}"#));
    assert!(harness.billing.requests.lock().unwrap().is_empty());
}

#[test]
fn first_calendar_year_and_leap_day_are_valid() {
    let parsed = decode_capture_query(b"start_date=0001-01-01&end_date=2024-02-29").unwrap();
    assert_eq!(parsed.start_date, NaiveDate::from_ymd_opt(1, 1, 1).unwrap());
    assert_eq!(
        parsed.end_date,
        NaiveDate::from_ymd_opt(2024, 2, 29).unwrap()
    );
}

#[tokio::test]
async fn midnight_datetimes_keep_their_calendar_dates() {
    let harness = empty_harness(
        FakeBilling::ok(String::from(r#"{"data":[]}"#)),
        FakeCredentials::with_key("admin"),
    );
    let query = window(
        "2026-09-17T00:00:00Z",
        "2026-09-18T00:00:00.0000001%2B05:30",
    );
    let reply = call(&harness, Some(admin()), &query).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_spend_request(&harness);
}

#[rstest]
#[case::both(
    "start_date=2026-09-17T01:00:00Z&end_date=2026-09-18T00:00:00.000001Z",
    &["start_date", "end_date"]
)]
#[case::end_only(
    include_str!("tests/fixtures/midnight-and-fraction.txt"),
    &["end_date"]
)]
#[tokio::test]
async fn nonzero_hours_and_microseconds_are_inexact_dates(
    #[case] query: &str,
    #[case] fields: &[&str],
) {
    let harness = empty_harness(
        FakeBilling::ok(String::from(r#"{"data":[]}"#)),
        FakeCredentials::with_key("admin"),
    );
    let reply = call(&harness, Some(admin()), query).await;
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    let message = "Datetimes provided to dates should have zero time - e.g. be exact dates";
    let issues: Vec<String> = fields
        .iter()
        .map(|field| issue("date_from_datetime_inexact", field, message))
        .collect();
    assert_eq!(
        reply.body,
        format!(r#"{{"detail":[{}]}}"#, issues.join(","))
    );
    assert!(harness.billing.requests.lock().unwrap().is_empty());
}

#[test]
fn malformed_datetimes_report_the_time_parser_reason() {
    let errors =
        decode_capture_query(b"start_date=2026-09-17T24:00:00Z&end_date=2026-09-18").unwrap_err();
    assert_eq!(errors.issues.len(), 1);
    let error = errors.issues.first().unwrap();
    assert_eq!(error.kind, "date_from_datetime_parsing");
    assert_eq!(error.loc, ["query", "start_date"]);
    assert_eq!(
        error.msg,
        "Input should be a valid date or datetime, hour value is outside expected range of 0-23"
    );
}

async fn threshold_reply(harness: &Harness, threshold: &str) -> Reply {
    call(
        harness,
        Some(admin()),
        &format!(
            "{}&threshold={threshold}",
            window("2026-09-17", "2026-09-18")
        ),
    )
    .await
}

fn threshold_issue(reply: &Reply, kind: &str, message: &str) {
    assert_eq!(reply.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        reply.body,
        format!(r#"{{"detail":[{}]}}"#, issue(kind, "threshold", message))
    );
}

#[tokio::test]
async fn the_threshold_is_strictly_positive_and_at_most_one() {
    let harness = empty_harness(
        FakeBilling::ok(String::from(r#"{"data":[]}"#)),
        FakeCredentials::with_key("admin"),
    );
    let zero = threshold_reply(&harness, "0").await;
    threshold_issue(&zero, "greater_than", "Input should be greater than 0");
    let above = threshold_reply(&harness, "1.01").await;
    threshold_issue(
        &above,
        "less_than_equal",
        "Input should be less than or equal to 1",
    );
    let not_a_number = threshold_reply(&harness, "nan").await;
    threshold_issue(
        &not_a_number,
        "less_than_equal",
        "Input should be less than or equal to 1",
    );
    let one = threshold_reply(&harness, "1").await;
    assert_eq!(one.status, StatusCode::OK);
}

#[tokio::test]
async fn a_non_admin_answers_403_before_the_database_check() {
    let harness = Harness {
        spend: None,
        billing: Arc::new(FakeBilling::ok(String::from(r#"{"data":[]}"#))),
        credentials: Arc::new(FakeCredentials::with_key("admin")),
    };
    let reply = call(
        &harness,
        Some(non_admin()),
        &window("2026-09-17", "2026-09-18"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    assert_eq!(
        reply.body,
        r#"{"detail":"Only proxy admins can read the capture rate"}"#
    );
}

#[rstest]
#[case::master(admin())]
#[case::viewer(caller_through_key_stage(r#"{"user_id":"viewer","user_role":"proxy_admin_viewer"}"#).principal)]
#[tokio::test]
async fn an_admin_without_a_database_answers_500(#[case] caller: Principal) {
    let harness = Harness {
        spend: None,
        billing: Arc::new(FakeBilling::ok(String::from(r#"{"data":[]}"#))),
        credentials: Arc::new(FakeCredentials::with_key("admin")),
    };
    let reply = call(&harness, Some(caller), &window("2026-09-17", "2026-09-18")).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        reply.body,
        r#"{"detail":"DB not connected. This endpoint needs a database; set DATABASE_URL to a PostgreSQL connection string (postgresql://...) to enable it. See https://docs.litellm.ai/docs/proxy/virtual_keys"}"#
    );
}

#[tokio::test]
async fn a_reversed_range_answers_400_after_the_database_check() {
    let harness = empty_harness(
        FakeBilling::ok(String::from(r#"{"data":[]}"#)),
        FakeCredentials::with_key("admin"),
    );
    let reply = call(&harness, Some(admin()), &window("2026-09-18", "2026-09-17")).await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body,
        r#"{"detail":"end_date must not be before start_date"}"#
    );
}

#[tokio::test]
async fn one_hundred_eighty_days_are_refused_and_one_less_is_read() {
    let harness = empty_harness(
        FakeBilling::ok(String::from(r#"{"data":[]}"#)),
        FakeCredentials::with_key("admin"),
    );
    let start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
    let too_far = start.checked_add_days(Days::new(180)).unwrap();
    let reply = call(
        &harness,
        Some(admin()),
        &window("2026-01-01", &too_far.format("%Y-%m-%d").to_string()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.body,
        r#"{"detail":"Date range too large; maximum is 180 days"}"#
    );
    let allowed = start.checked_add_days(Days::new(179)).unwrap();
    let allowed_reply = call(
        &harness,
        Some(admin()),
        &window("2026-01-01", &allowed.format("%Y-%m-%d").to_string()),
    )
    .await;
    assert_eq!(allowed_reply.status, StatusCode::OK);
}

#[tokio::test]
async fn a_single_day_range_is_read() {
    let harness = empty_harness(
        FakeBilling::ok(String::from(r#"{"data":[]}"#)),
        FakeCredentials::with_key("admin"),
    );
    let reply = call(&harness, Some(admin()), &window("2026-09-17", "2026-09-17")).await;
    assert_eq!(reply.status, StatusCode::OK);
}

#[tokio::test]
async fn a_missing_admin_key_answers_503_without_reading_the_bill() {
    let harness = empty_harness(
        FakeBilling::ok(String::from(r#"{"data":[]}"#)),
        FakeCredentials::missing(),
    );
    let reply = call(&harness, Some(admin()), &window("2026-09-17", "2026-09-18")).await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        reply.body,
        r#"{"detail":"OPENAI_ADMIN_KEY is not set on the proxy, so the openai bill cannot be read"}"#
    );
    assert!(harness.billing.requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_failed_bill_answers_502_with_the_provider_detail() {
    let harness = empty_harness(
        FakeBilling::status(500, "boom"),
        FakeCredentials::with_key("admin"),
    );
    let reply = call(&harness, Some(admin()), &window("2026-09-17", "2026-09-18")).await;
    assert_eq!(reply.status, StatusCode::BAD_GATEWAY);
    assert_eq!(
        reply.body,
        r#"{"detail":"Could not read the openai bill: HTTP 500: boom"}"#
    );
}

fn assert_report(body_text: &str) {
    let body: Json = serde_json::from_str(body_text).unwrap();
    let Json::Object(fields) = body else {
        panic!("the report is a JSON object");
    };
    assert_eq!(
        fields.get("provider"),
        Some(&Json::Text("openai".to_owned()))
    );
    assert_eq!(
        fields.get("start_date"),
        Some(&Json::Text("2026-09-17".to_owned()))
    );
    assert_eq!(
        fields.get("end_date"),
        Some(&Json::Text("2026-09-18".to_owned()))
    );
    let Some(Json::Number(captured)) = fields.get("captured_spend") else {
        panic!("captured_spend is a number");
    };
    assert_eq!(captured.as_f64(), Some(13.0_f64));
    let Some(Json::Number(provider)) = fields.get("provider_spend") else {
        panic!("provider_spend is a number");
    };
    assert_eq!(provider.as_f64(), Some(15.0_f64));
    assert_eq!(fields.get("below_threshold"), Some(&Json::Bool(true)));
    let Some(Json::List(days)) = fields.get("days") else {
        panic!("the report lists its days");
    };
    assert_eq!(days.len(), 2);
}

fn assert_billing_request(harness: &Harness) {
    let requests = harness.billing.requests.lock().unwrap();
    let request = requests.first().unwrap();
    assert_eq!(request.url, "https://api.openai.com/v1/organization/costs");
    let projects: Vec<_> = request
        .query
        .iter()
        .filter(|(name, _)| name == "project_ids[]")
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(projects, ["p1", "p2"]);
    let authorization = request.headers.get(AUTHORIZATION).unwrap();
    assert_eq!(authorization.to_str().unwrap(), "Bearer admin");
    drop(requests);
}

fn assert_spend_request(harness: &Harness) {
    let spend_requests = harness.spend.as_ref().unwrap().requests.lock().unwrap();
    assert_eq!(
        *spend_requests.first().unwrap(),
        (
            NaiveDate::from_ymd_opt(2026, 9, 17).unwrap(),
            NaiveDate::from_ymd_opt(2026, 9, 18).unwrap()
        )
    );
}

#[tokio::test]
async fn the_report_compares_captured_against_provider_spend() {
    let mut days = BTreeMap::new();
    days.insert("2026-09-17".to_owned(), decimal("8.0"));
    days.insert("2026-09-18".to_owned(), decimal("5.0"));
    let harness = Harness {
        spend: Some(Arc::new(FakeSpend::new(days))),
        billing: Arc::new(FakeBilling::ok(billing_page(&[
            ("2026-09-17", "10.0"),
            ("2026-09-18", "5.0"),
        ]))),
        credentials: Arc::new(FakeCredentials::with_key("admin")),
    };
    let reply = call(
        &harness,
        Some(admin()),
        &format!(
            "{}&project_ids=p1&project_ids=p2",
            window("2026-09-17", "2026-09-18")
        ),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_report(&reply.body);
    assert_billing_request(&harness);
    assert_spend_request(&harness);
}

#[tokio::test]
async fn a_lookup_failure_answers_500() {
    let harness = Harness {
        spend: Some(Arc::new(FakeSpend::new(BTreeMap::new()))),
        billing: Arc::new(FakeBilling::ok(String::from(r#"{"data":[]}"#))),
        credentials: Arc::new(FakeCredentials {
            key: None,
            failures: true,
        }),
    };
    let reply = call(&harness, Some(admin()), &window("2026-09-17", "2026-09-18")).await;
    assert_eq!(reply.status, StatusCode::INTERNAL_SERVER_ERROR);
}

#[tokio::test]
async fn the_query_decoder_defaults_provider_and_threshold() {
    let query = decode_capture_query(b"start_date=2026-09-17&end_date=2026-09-18").unwrap();
    assert_eq!(query.provider, SpendCaptureProvider::Openai);
    assert_eq!(query.threshold, decimal("0.9"));
    assert!(query.project_ids.is_empty());
}
