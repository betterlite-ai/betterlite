use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use betterlite_config::sections::database_urls::Settings as DatabaseUrlSettings;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use chrono::{TimeZone as _, Utc};
use rstest::rstest;
use secrecy::ExposeSecret;

use crate::spend::diagnostics::query::{
    ChartQuery, DecodedSpendDiagnostics, EndUserSpendBody, decode_chart_query,
    decode_end_users_body, decode_spend_diagnostics,
};
use crate::spend::diagnostics::refresh::{PostgresViewRefresh, REFRESH_TIMEOUT};
use crate::spend::diagnostics::state::{Clock as _, SystemClock, production_state};

#[test]
fn the_refresh_timeout_is_lite_llms_six_thousand_seconds() {
    assert_eq!(REFRESH_TIMEOUT.as_secs(), 6000);
}

#[test]
fn a_repeated_query_parameter_keeps_its_last_value() {
    let query = decode_chart_query(b"model_group=first&model_group=last&start_date=2024-01-01");
    assert_eq!(query.model_group.as_deref(), Some("last"));
    assert_eq!(query.start_date.as_deref(), Some("2024-01-01"));
    assert_eq!(query.end_date, None);
}

#[rstest]
#[case::empty(b"")]
#[case::null(b"null")]
#[case::padded_null(b"  null\n")]
fn an_absent_end_user_body_takes_the_defaults(#[case] body: &[u8]) {
    let decoded = decode_end_users_body(body).unwrap();
    assert_eq!(decoded, EndUserSpendBody::default());
}

#[test]
fn the_end_user_body_parses_an_offset_and_a_date_only() {
    let decoded = decode_end_users_body(
        br#"{"startTime":"2024-01-02T03:04:05+02:00","endTime":"2024-01-03","api_key":"sk-kept"}"#,
    )
    .unwrap();
    let api_key = decoded.api_key.as_ref().map(ExposeSecret::expose_secret);
    assert_eq!(api_key, Some("sk-kept"));
    assert_eq!(
        decoded.start_time,
        Some(Utc.with_ymd_and_hms(2024, 1, 2, 1, 4, 5).unwrap())
    );
    assert_eq!(
        decoded.end_time,
        Some(Utc.with_ymd_and_hms(2024, 1, 3, 0, 0, 0).unwrap())
    );
}

#[test]
fn the_end_user_body_equality_reads_the_key_and_the_times() {
    let base = decode_end_users_body(br#"{"api_key":"first","startTime":1704164645}"#).unwrap();
    let same = decode_end_users_body(br#"{"api_key":"first","startTime":1704164645}"#).unwrap();
    let key = decode_end_users_body(br#"{"api_key":"second","startTime":1704164645}"#).unwrap();
    let start = decode_end_users_body(br#"{"api_key":"first","startTime":1704164646}"#).unwrap();
    let end = decode_end_users_body(
        br#"{"api_key":"first","startTime":1704164645,"endTime":1704164646}"#,
    )
    .unwrap();
    let missing_key = decode_end_users_body(br#"{"startTime":1704164645}"#).unwrap();
    assert_eq!(base, same);
    assert_ne!(base, key);
    assert_ne!(base, start);
    assert_ne!(base, end);
    assert_ne!(base, missing_key);
}

#[test]
fn a_numeric_epoch_counts_as_seconds() {
    let decoded = decode_end_users_body(br#"{"startTime":1704164645}"#).unwrap();
    assert_eq!(
        decoded.start_time,
        Some(Utc.with_ymd_and_hms(2024, 1, 2, 3, 4, 5).unwrap())
    );
}

#[test]
fn an_invalid_end_user_time_is_a_body_error() {
    let text_error = decode_end_users_body(br#"{"endTime":"not a time"}"#)
        .expect_err("a malformed datetime text is rejected");
    assert!(!text_error.to_string().is_empty());
    let type_error =
        decode_end_users_body(br#"{"startTime":true}"#).expect_err("a boolean is not a datetime");
    assert!(!type_error.to_string().is_empty());
}

#[test]
fn the_tagged_decoder_reads_both_payloads() {
    let chart = decode_spend_diagnostics(b"chart\nmodel_group=gpt-4").expect("a chart tag");
    assert_eq!(
        chart,
        DecodedSpendDiagnostics::ChartQuery(ChartQuery {
            model_group: Some("gpt-4".to_owned()),
            start_date: None,
            end_date: None,
        })
    );
    let body = decode_spend_diagnostics(b"body\n{}").expect("a body tag");
    assert_eq!(
        body,
        DecodedSpendDiagnostics::EndUsersBody(Ok(EndUserSpendBody::default()))
    );
    assert_eq!(decode_spend_diagnostics(b"other\n{}"), None);
}

#[tokio::test]
async fn the_refresh_connection_resolves_the_cli_database_url() {
    let settings = DatabaseUrlSettings::default();
    let environment = BTreeMap::from([(
        "DATABASE_URL".to_owned(),
        "postgresql://user:pass@localhost:5432/db".to_owned(),
    )]);
    let configured = PostgresViewRefresh::from_settings(
        &settings,
        &environment,
        &SecretLookup::environment_only(),
    )
    .await;
    assert!(configured.is_some());
    let empty = BTreeMap::new();
    let absent =
        PostgresViewRefresh::from_settings(&settings, &empty, &SecretLookup::environment_only())
            .await;
    assert!(absent.is_none());
}

#[test]
fn the_system_clock_moves_with_the_wall_clock() {
    let now = SystemClock.now();
    assert!(now > Utc.with_ymd_and_hms(2024, 1, 1, 0, 0, 0).unwrap());
}

#[test]
fn the_production_state_without_a_store_has_no_ports() {
    let state = production_state(
        None,
        &DatabaseUrlSettings::default(),
        &BTreeMap::new(),
        &SecretLookup::environment_only(),
    );
    assert!(state.store.is_none());
    assert!(state.refresh.is_none());
}

#[rstest]
fn replays_the_spend_diagnostics_corpus(#[files("fuzz/corpus/spend_diagnostics/*")] path: PathBuf) {
    let bytes = fs::read(path).expect("the corpus seed is readable");
    let decoded = decode_spend_diagnostics(&bytes).expect("the seed names a decoder");
    let again = decode_spend_diagnostics(&bytes).expect("the seed names a decoder");
    assert_eq!(decoded, again);
}

#[tokio::test]
async fn connector_task_retains_invalid_database_options() {
    use crate::spend::runtime::canceller::{ConnectorError, connection_options};
    use betterlite_db::database_tls::options::ConnectionOptionsError;
    use secrecy::SecretString;

    let url = SecretString::from("postgresql://localhost/db?pgbouncer=invalid");
    let error = connection_options(url).await.unwrap_err();
    assert!(matches!(
        error,
        ConnectorError::Options(ConnectionOptionsError::PgbouncerFlag { .. })
    ));
}
