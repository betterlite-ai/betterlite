#![cfg(test)]

use rstest::rstest;
use serde::Deserialize;
use std::process::Output;
use std::str::from_utf8;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

const BINARY: &str = env!("CARGO_BIN_EXE_betterlite-gateway");
const WORKERS_WARNING: &str = "betterlite-gateway serves every request from one process, so the workers setting has no effect";
const CONFIG_ERROR: &str = "failed to read or resolve configuration";
const ENABLED: (&str, &str) = ("LITELLM_PGBOUNCER_ENABLED", "true");

#[derive(Deserialize)]
struct LogLine {
    level: String,
    message: String,
    workers: Option<i64>,
}

// A private directory keeps even parallel runs from accidentally starting a server.
async fn launched(flags: &[&str], variables: &[(&str, &str)]) -> Output {
    let directory = tempfile::tempdir().unwrap();
    let mut command = Command::new("setpriv");
    command
        .env_clear()
        .envs(variables.iter().copied())
        .args(["--pdeathsig", "KILL", "--", BINARY, "--config"])
        .arg(directory.path().join("missing.yaml"))
        .args(flags)
        .kill_on_drop(true);
    timeout(Duration::from_secs(120), command.output())
        .await
        .unwrap()
        .unwrap()
}

fn log_lines(output: &Output) -> Vec<LogLine> {
    from_utf8(&output.stderr)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn pooler_refusal_exits_one_before_the_config_loads() {
    let output = launched(
        &["--workers", "4"],
        &[
            ENABLED,
            ("DATABASE_HOST", "db.internal"),
            ("DATABASE_USER", "gateway"),
            ("DATABASE_PASSWORD", "pooler-case-password"),
            ("KEEPALIVE_TIMEOUT", "abc"),
        ],
    )
    .await;
    assert_eq!(output.status.code(), Some(1_i32));
    let lines = log_lines(&output);
    assert_eq!(lines.len(), 1_usize);
    let error = lines.first().unwrap();
    assert_eq!(error.level, "ERROR");
    assert_eq!(
        error.message,
        "betterlite gateway: in-container pgbouncer could not start: LITELLM_PGBOUNCER_ENABLED is set but no DATABASE_URL could be assembled"
    );
    assert!(
        !from_utf8(&output.stderr)
            .unwrap()
            .contains("pooler-case-password")
    );
    assert!(output.stdout.is_empty());
}

#[tokio::test]
async fn pooler_scheme_error_hides_credentials() {
    let output = launched(
        &[],
        &[
            ENABLED,
            ("DATABASE_URL", "mysql://user:private@db.internal/data"),
        ],
    )
    .await;
    assert_eq!(output.status.code(), Some(1_i32));
    let lines = log_lines(&output);
    assert_eq!(lines.len(), 1_usize);
    let error = lines.first().unwrap();
    assert_eq!(error.level, "ERROR");
    assert!(
        error
            .message
            .starts_with("betterlite gateway: DATABASE_URL uses unsupported scheme 'mysql'")
    );
    let stderr = from_utf8(&output.stderr).unwrap();
    assert!(!stderr.contains("private"));
    assert!(!stderr.contains("db.internal"));
    assert!(output.stdout.is_empty());
}

#[rstest]
#[case::keep_alive(
    "KEEPALIVE_TIMEOUT",
    "abc",
    2_i32,
    "Invalid value for '--timeout-keep-alive': 'abc' is not a valid integer."
)]
#[case::empty_timeout(
    "KEEPALIVE_TIMEOUT",
    "",
    2_i32,
    "Invalid value for '--timeout-keep-alive': '' is not a valid integer."
)]
#[case::workers(
    "WEB_CONCURRENCY",
    "x",
    1_i32,
    "environment variable WEB_CONCURRENCY is not a valid integer: 'x'"
)]
#[case::empty_workers(
    "WEB_CONCURRENCY",
    "",
    1_i32,
    "environment variable WEB_CONCURRENCY is not a valid integer: ''"
)]
#[case::uvicorn_workers(
    "UVICORN_WORKERS",
    "x",
    2_i32,
    "Invalid value for '--workers': 'x' is not a valid integer."
)]
#[tokio::test]
async fn keep_alive_and_workers_env_errors(
    #[case] name: &str,
    #[case] value: &str,
    #[case] status: i32,
    #[case] message: &str,
) {
    let output = launched(&[], &[(name, value)]).await;
    assert_eq!(output.status.code(), Some(status));
    let lines = log_lines(&output);
    assert_eq!(lines.len(), 1_usize);
    let error = lines.first().unwrap();
    assert_eq!(error.level, "ERROR");
    assert_eq!(error.message, format!("betterlite gateway: {message}"));
}

#[rstest]
#[case::flag(&["--workers", "4", "--timeout-keep-alive=30"], &[("KEEPALIVE_TIMEOUT", "abc")], 4_i64)]
#[case::env(&[], &[("WEB_CONCURRENCY", "2")], 2_i64)]
#[tokio::test]
async fn ignored_workers_warn_once_before_config_error(
    #[case] flags: &[&str],
    #[case] variables: &[(&str, &str)],
    #[case] workers: i64,
) {
    let output = launched(flags, variables).await;
    assert_eq!(output.status.code(), Some(1_i32));
    let lines = log_lines(&output);
    assert_eq!(lines.len(), 2_usize);
    let warning = lines.first().unwrap();
    assert_eq!(warning.level, "WARN");
    assert_eq!(warning.message, WORKERS_WARNING);
    assert_eq!(warning.workers, Some(workers));
    let error = lines.last().unwrap();
    assert_eq!(error.level, "ERROR");
    assert_eq!(error.message, CONFIG_ERROR);
}

#[rstest]
#[case::default(&[], &[])]
#[case::one(&["--workers", "1"], &[("WEB_CONCURRENCY", "x")])]
#[case::zero(&["--workers", "0"], &[("DATABASE_URL", ""), ENABLED])]
#[case::assembled(&[], &[ENABLED, ("DATABASE_HOST", "db"), ("DATABASE_USER", "user"), ("DATABASE_NAME", "data"), ("DATABASE_PASSWORD", "private")])]
#[case::pinned(&[], &[ENABLED, ("DATABASE_URL", "postgresql://user:private@db/data"), ("LITELLM_PGBOUNCER_BINARY", "/missing/pgbouncer")])]
#[tokio::test]
async fn pooler_success_without_ignored_workers(
    #[case] flags: &[&str],
    #[case] variables: &[(&str, &str)],
) {
    let output = launched(flags, variables).await;
    assert_eq!(output.status.code(), Some(1_i32));
    let lines = log_lines(&output);
    assert_eq!(lines.len(), 1_usize);
    let error = lines.first().unwrap();
    assert_eq!(error.level, "ERROR");
    assert_eq!(error.message, CONFIG_ERROR);
    assert!(!from_utf8(&output.stderr).unwrap().contains("private"));
}

#[rstest]
#[case::workers("--workers=x")]
#[case::keep_alive("--timeout-keep-alive=x")]
#[case::unsupported("--reload")]
#[tokio::test]
async fn pooler_check_follows_cli_validation(#[case] option: &str) {
    let output = launched(&[option], &[ENABLED]).await;
    assert_eq!(output.status.code(), Some(2_i32));
    let stderr = from_utf8(&output.stderr).unwrap();
    assert!(stderr.contains("error:"));
    assert!(!stderr.contains("LITELLM_PGBOUNCER_ENABLED"));
}
