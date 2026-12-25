use rstest::rstest;
use tokio_postgres::Client;

use super::{connect, dashboard_error, dashboard_seed, disconnect, provision, spend_log};
use crate::connection::{PostgresFixture, RandomDatabaseName};
use crate::dashboard::{DashboardFixtureError, DashboardSeed, ErrorLogSeed};
use crate::error::FixtureError;
use crate::seed::FixtureSeed;
use crate::tests::postgres_url;

const STORED_ERRORS: &str = "SELECT concat_ws('|', \"request_id\", \
    to_char(\"startTime\", 'YYYY-MM-DD HH24:MI:SS.MS'), \
    to_char(\"endTime\", 'YYYY-MM-DD HH24:MI:SS.MS'), \
    \"api_base\", \"model_group\", \"litellm_model_name\", \"model_id\", \
    \"request_kwargs\"::text, \"exception_type\", \"exception_string\", \"status_code\") \
    FROM \"LiteLLM_ErrorLogs\" ORDER BY \"request_id\"";

const STORED_STAMPS: &str = "SELECT concat_ws('|', \"request_id\", \
    coalesce(\"organization_id\", '<null>')) \
    FROM \"LiteLLM_SpendLogs\" ORDER BY \"request_id\"";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Expected {
    Accepted,
    TooMany,
    Duplicate,
    Text(&'static str),
}

fn error_log(request_id: &str) -> ErrorLogSeed {
    ErrorLogSeed {
        request_id: request_id.to_owned(),
        start_time: "2026-01-01T10:00:00.123".to_owned(),
        end_time: "2026-01-01T10:00:01.000".to_owned(),
        api_base: "https://east.example".to_owned(),
        model_group: "gpt-a".to_owned(),
        status_code: "429".to_owned(),
    }
}

fn error_seed(error_logs: Vec<ErrorLogSeed>) -> FixtureSeed {
    let mut stamped = spend_log("req-stamped", 0);
    stamped.organization_id = Some("org-red".to_owned());
    let mut seed = dashboard_seed(Vec::new());
    seed.dashboard = Some(DashboardSeed {
        logs: vec![stamped, spend_log("req-unstamped", 1)],
        error_logs,
    });
    seed
}

fn round_trip_errors() -> Vec<ErrorLogSeed> {
    let mut bare = error_log("err-bare");
    bare.api_base = String::new();
    bare.model_group = String::new();
    bare.status_code = String::new();
    vec![error_log("err-429"), bare, error_log("req-stamped")]
}

async fn stored(client: &Client, statement: &str) -> Vec<String> {
    client
        .query(statement, &[])
        .await
        .unwrap()
        .iter()
        .map(|row| row.get(0))
        .collect()
}

#[tokio::test]
async fn dashboard_error_logs_and_organization_stamps_round_trip() {
    let admin_url = postgres_url();
    let fixture = provision(&admin_url, &error_seed(round_trip_errors())).await;
    let (client, driver) = connect(&fixture.options.url).await;
    assert_eq!(
        stored(&client, STORED_STAMPS).await,
        ["req-stamped|org-red", "req-unstamped|<null>"],
        "a seeded organization stamp lands in the spend log column the org report filters on"
    );
    assert_eq!(
        stored(&client, STORED_ERRORS).await,
        [
            "err-429|2026-01-01 10:00:00.123|2026-01-01 10:00:01.000|https://east.example|gpt-a|||{}|||429",
            "err-bare|2026-01-01 10:00:00.123|2026-01-01 10:00:01.000|||||{}|||",
            "req-stamped|2026-01-01 10:00:00.123|2026-01-01 10:00:01.000|https://east.example|gpt-a|||{}|||429",
        ],
        "omitted error log columns keep the pinned schema's empty defaults"
    );
    disconnect(client, driver).await;
    fixture.close_async().await.unwrap();
}

#[tokio::test]
async fn dashboard_error_log_insert_failure_names_the_row() {
    let admin_url = postgres_url();
    let mut log = error_log("err-time");
    log.start_time = "not-a-timestamp".to_owned();
    let seed = error_seed(vec![error_log("err-first"), log]);
    let result = PostgresFixture::provision_with_name_generator(
        Some(&admin_url),
        &seed,
        &mut RandomDatabaseName,
    )
    .resolve()
    .await;
    assert!(matches!(
        result,
        Err(FixtureError::Dashboard(
            DashboardFixtureError::ErrorLogInsert { row: 1, .. }
        ))
    ));
}

fn excess_errors() -> Vec<ErrorLogSeed> {
    (0..=256)
        .map(|index| error_log(&format!("err-{index}")))
        .collect()
}

fn boundary_errors() -> Vec<ErrorLogSeed> {
    let mut logs = (0_usize..256)
        .map(|index| error_log(&format!("err-{index}")))
        .collect::<Vec<_>>();
    let first = logs.first_mut().expect("boundary error logs are not empty");
    first.request_id = "i".repeat(0x1000);
    first.api_base = "a".repeat(0x1000);
    logs
}

fn long_api_base() -> Vec<ErrorLogSeed> {
    let mut log = error_log("err-long");
    log.api_base = "a".repeat(0x1001);
    vec![log]
}

fn long_status_code() -> Vec<ErrorLogSeed> {
    let mut log = error_log("err-long");
    log.status_code = "4".repeat(0x1001);
    vec![log]
}

#[rstest]
#[case::too_many(excess_errors(), Expected::TooMany)]
#[case::duplicate_request_id(vec![error_log("err-same"), error_log("err-same")], Expected::Duplicate)]
#[case::long_api_base(long_api_base(), Expected::Text("api_base"))]
#[case::long_status_code(long_status_code(), Expected::Text("status_code"))]
#[case::boundary_rows(boundary_errors(), Expected::Accepted)]
#[case::shares_a_spend_log_id(vec![error_log("req-stamped")], Expected::Accepted)]
fn dashboard_seed_checks_error_logs(
    #[case] error_logs: Vec<ErrorLogSeed>,
    #[case] expected: Expected,
) {
    let seed = error_seed(error_logs);
    match expected {
        Expected::Accepted => seed.validate().unwrap(),
        Expected::TooMany => assert!(matches!(
            dashboard_error(&seed),
            DashboardFixtureError::TooManyErrorLogs {
                count: 257,
                limit: 256
            }
        )),
        Expected::Duplicate => assert!(matches!(
            dashboard_error(&seed),
            DashboardFixtureError::DuplicateErrorLogId { row: 1 }
        )),
        Expected::Text(wanted) => assert!(matches!(
            dashboard_error(&seed),
            DashboardFixtureError::ErrorLogTextTooLong { field, bytes: 0x1001, .. } if field == wanted
        )),
    }
}
