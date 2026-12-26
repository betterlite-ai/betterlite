#![cfg(test)]
use serde::Deserialize;
use serde_json::Deserializer;
use std::env;
use std::process::Output;
use std::time::Duration;
use tokio::process::Command;
use tokio::time::timeout;

const BINARY: &str = env!("CARGO_BIN_EXE_betterlite-gateway");
const WORKERS_WARNING: &str = "betterlite-gateway serves every request from one process, so the workers setting has no effect";

#[derive(Deserialize)]
struct LogLine {
    level: String,
    message: String,
    workers: Option<i64>,
}

// only the variables a case sets reach the gateway, and the missing config stops it right after the launch checks
async fn launched(flags: &[&str], variables: &[(&str, &str)]) -> Output {
    let missing = env::temp_dir().join("betterlite-gateway-launch-no-such-config.yaml");
    let mut command = Command::new(BINARY);
    command
        .env_clear()
        .envs(variables.iter().copied())
        .arg("--config")
        .arg(&missing)
        .args(flags)
        .kill_on_drop(true);
    timeout(Duration::from_secs(120), command.output())
        .await
        .unwrap()
        .unwrap()
}

// every stderr line is one JSON object, so the lines read as one stream of values
fn log_lines(output: &Output) -> Vec<LogLine> {
    Deserializer::from_slice(&output.stderr)
        .into_iter::<LogLine>()
        .collect::<Result<_, _>>()
        .unwrap()
}

#[tokio::test]
async fn pooler_refusal_exits_one_before_the_config_loads() {
    let output = launched(
        &[],
        &[
            ("LITELLM_PGBOUNCER_ENABLED", "true"),
            ("DATABASE_HOST", "db.internal"),
            ("DATABASE_USER", "gateway"),
            ("DATABASE_PASSWORD", "pooler-case-password"),
        ],
    )
    .await;
    assert_eq!(output.status.code(), Some(1_i32));
    let errors: Vec<String> = log_lines(&output)
        .into_iter()
        .filter(|line| line.level == "ERROR")
        .map(|line| line.message)
        .collect();
    assert_eq!(
        errors,
        [
            "betterlite gateway: in-container pgbouncer could not start: LITELLM_PGBOUNCER_ENABLED is set but no DATABASE_URL could be assembled"
        ]
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!stderr.contains("pooler-case-password"), "{stderr}");
}

#[tokio::test]
async fn keep_alive_variable_that_is_not_an_integer_exits_two() {
    let output = launched(&[], &[("KEEPALIVE_TIMEOUT", "abc")]).await;
    assert_eq!(output.status.code(), Some(2_i32));
    let lines = log_lines(&output);
    assert!(lines.iter().any(|line| line.message
        == "betterlite gateway: Invalid value for '--timeout-keep-alive': 'abc' is not a valid integer."));
}

#[tokio::test]
async fn ignored_workers_warn_once_and_the_keep_alive_flag_wins_over_the_variable() {
    let output = launched(
        &["--workers", "4", "--timeout-keep-alive=30"],
        &[("KEEPALIVE_TIMEOUT", "abc")],
    )
    .await;
    assert_eq!(output.status.code(), Some(1_i32));
    let lines = log_lines(&output);
    let workers: Vec<Option<i64>> = lines
        .iter()
        .filter(|line| line.message == WORKERS_WARNING)
        .map(|line| line.workers)
        .collect();
    assert_eq!(workers, [Some(4_i64)]);
    assert!(
        lines.iter().all(|line| !line.message.contains("keep-alive")
            && !line.message.contains("KEEPALIVE_TIMEOUT"))
    );
}
