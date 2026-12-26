#![cfg(test)]

use std::collections::BTreeMap;
use std::process::ExitCode;

use betterlite_config::loader::ConfigLoader;
use betterlite_db::database_urls::error::DatabaseUrlError;
use clap::Parser as _;
use rstest::rstest;

use super::{LaunchError, LaunchFlags, check_pooler, component_args, resolve};
use crate::cli::Cli;

const ENABLED: (&str, &str) = ("LITELLM_PGBOUNCER_ENABLED", "true");
const IAM: (&str, &str) = ("IAM_TOKEN_DB_AUTH", "true");
const POOLED: (&str, &str) = ("LITELLM_PGBOUNCER_POOLED_DATABASE_URL", "true");
const POOLER_REFUSAL: &str = "in-container pgbouncer could not start: LITELLM_PGBOUNCER_ENABLED is set but no DATABASE_URL could be assembled";

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

#[rstest]
#[case::pooler_off(&[])]
#[case::pooler_on_with_a_database_url(&[ENABLED, ("DATABASE_URL", "postgresql://gateway@db.internal/litellm")])]
#[case::pooler_on_with_an_empty_database_url(&[ENABLED, ("DATABASE_URL", "")])]
#[case::pooler_on_with_an_assembled_url(&[ENABLED, ("DATABASE_HOST", "db.internal"), ("DATABASE_USER", "gateway"), ("DATABASE_NAME", "litellm")])]
#[case::pooler_on_under_token_auth(&[ENABLED, IAM])]
#[case::pooler_on_under_azure_token_auth(&[ENABLED, ("AZURE_POSTGRESQL_AUTH", "true")])]
#[case::pooler_on_with_a_marker_that_is_not_exactly_true(&[ENABLED, IAM, ("LITELLM_PGBOUNCER_POOLED_DATABASE_URL", "True")])]
#[case::marker_one(&[ENABLED, IAM, ("LITELLM_PGBOUNCER_POOLED_DATABASE_URL", "1")])]
#[case::empty_marker(&[ENABLED, IAM, ("LITELLM_PGBOUNCER_POOLED_DATABASE_URL", "")])]
#[case::pooler_on_with_a_pooled_database_url(&[ENABLED, IAM, POOLED, ("DATABASE_URL", "postgresql://127.0.0.1:6432/litellm")])]
fn pooler_check_lets_the_gateway_start(#[case] pairs: &[(&str, &str)]) {
    check_pooler(&environment(pairs)).unwrap();
}

#[test]
fn pooler_marker_name_is_exact() {
    let variables = environment(&[
        ENABLED,
        IAM,
        ("litellm_pgbouncer_pooled_database_url", "true"),
    ]);
    check_pooler(&variables).unwrap();
}

#[rstest]
#[case::pooler_on_with_nothing_else(&[ENABLED])]
#[case::pooler_on_with_only_a_lowercase_url(&[ENABLED, ("database_url", "postgresql://gateway@db.internal/litellm")])]
#[case::pooler_on_without_a_database_name(&[ENABLED, ("DATABASE_HOST", "db.internal"), ("DATABASE_USER", "gateway")])]
#[case::pooler_on_under_token_auth_with_the_pooled_marker(&[ENABLED, IAM, POOLED])]
#[case::azure_pooled(&[ENABLED, ("AZURE_POSTGRESQL_AUTH", "true"), POOLED])]
#[case::pooler_on_under_token_auth_ignores_the_assembled_url(&[ENABLED, IAM, POOLED, ("DATABASE_HOST", "db.internal"), ("DATABASE_USER", "gateway"), ("DATABASE_NAME", "litellm")])]
fn pooler_check_refuses_without_a_writer_url(#[case] pairs: &[(&str, &str)]) {
    let refused = check_pooler(&environment(pairs)).unwrap_err();
    assert!(matches!(refused, LaunchError::PoolerWithoutDatabase));
    assert_eq!(refused.to_string(), POOLER_REFUSAL);
    assert_eq!(refused.exit_code(), ExitCode::FAILURE);
}

#[test]
fn pooler_check_reports_the_scheme_error_first() {
    let refused =
        check_pooler(&environment(&[ENABLED, ("DIRECT_URL", "mysql://h/db")])).unwrap_err();
    assert!(matches!(
        refused,
        LaunchError::Url(DatabaseUrlError::UnsupportedScheme { .. })
    ));
    assert!(
        refused
            .to_string()
            .starts_with("DIRECT_URL uses unsupported scheme 'mysql'")
    );
    assert_eq!(refused.exit_code(), ExitCode::FAILURE);
}

#[rstest]
#[case::writer("DATABASE_URL")]
#[case::direct("DIRECT_URL")]
#[case::replica("DATABASE_URL_READ_REPLICA")]
fn pooler_scheme_precedes_settings(#[case] name: &str) {
    let refused = check_pooler(&environment(&[
        (name, "mysql://user:private@db/db"),
        ("LITELLM_PGBOUNCER_ENABLED", "maybe"),
    ]))
    .unwrap_err();
    assert!(matches!(
        refused,
        LaunchError::Url(DatabaseUrlError::UnsupportedScheme { .. })
    ));
    assert!(refused.to_string().starts_with(name));
    assert!(!refused.to_string().contains("private"));
}

#[test]
fn pooler_check_reports_a_bad_enabled_flag_as_a_pool_settings_error() {
    let refused =
        check_pooler(&environment(&[("LITELLM_PGBOUNCER_ENABLED", "maybe")])).unwrap_err();
    assert!(matches!(refused, LaunchError::Pool(_)));
    assert_eq!(refused.exit_code(), ExitCode::FAILURE);
}

#[test]
fn pooler_check_reads_the_database_settings_before_the_pool_settings() {
    let refused = check_pooler(&environment(&[
        ("IAM_TOKEN_DB_AUTH", "maybe"),
        ("LITELLM_PGBOUNCER_ENABLED", "maybe"),
    ]))
    .unwrap_err();
    assert!(matches!(refused, LaunchError::Settings(_)));
}

#[rstest]
#[case::keep_alive_flag_over_a_broken_variable(Some(30_i64), &[("KEEPALIVE_TIMEOUT", "abc")], 30_i64, true)]
#[case::keep_alive_flag_over_a_broken_uvicorn_variable(Some(30_i64), &[("UVICORN_TIMEOUT_KEEP_ALIVE", "abc")], 30_i64, true)]
#[case::keep_alive_variable(None, &[("KEEPALIVE_TIMEOUT", "75")], 75_i64, true)]
#[case::keep_alive_variable_with_spaces(None, &[("KEEPALIVE_TIMEOUT", " 75 ")], 75_i64, true)]
#[case::keep_alive_variable_over_a_broken_uvicorn_variable(None, &[("KEEPALIVE_TIMEOUT", "75"), ("UVICORN_TIMEOUT_KEEP_ALIVE", "abc")], 75_i64, true)]
#[case::keep_alive_uvicorn_variable(None, &[("UVICORN_TIMEOUT_KEEP_ALIVE", "40")], 40_i64, true)]
#[case::keep_alive_empty_uvicorn_variable_is_absent(None, &[("UVICORN_TIMEOUT_KEEP_ALIVE", "")], 5_i64, false)]
#[case::keep_alive_default(None, &[], 5_i64, false)]
#[case::lowercase(None, &[("keepalive_timeout", "abc")], 5_i64, false)]
#[case::explicit_zero(None, &[("KEEPALIVE_TIMEOUT", "0")], 0_i64, true)]
fn keep_alive_resolves_flag_then_variables_then_default(
    #[case] flag: Option<i64>,
    #[case] pairs: &[(&str, &str)],
    #[case] seconds: i64,
    #[case] given: bool,
) {
    let flags = LaunchFlags {
        workers: None,
        timeout_keep_alive: flag,
    };
    let settings = resolve(&flags, &environment(pairs)).unwrap();
    assert_eq!(settings.keep_alive_seconds, seconds);
    assert_eq!(settings.keep_alive_given, given);
}

#[rstest]
#[case::keep_alive_empty("KEEPALIVE_TIMEOUT", "")]
#[case::keep_alive_not_a_number("KEEPALIVE_TIMEOUT", "abc")]
#[case::keep_alive_uvicorn_not_a_number("UVICORN_TIMEOUT_KEEP_ALIVE", "abc")]
fn keep_alive_refuses_a_bad_variable_with_clicks_message(
    #[case] variable: &str,
    #[case] value: &str,
) {
    let flags = LaunchFlags {
        workers: None,
        timeout_keep_alive: None,
    };
    let refused = resolve(&flags, &environment(&[(variable, value)])).unwrap_err();
    assert_eq!(
        refused.to_string(),
        format!("Invalid value for '--timeout-keep-alive': '{value}' is not a valid integer.")
    );
    assert_eq!(refused.exit_code(), ExitCode::from(2));
}

#[rstest]
#[case::keep_alive_separate(&["--timeout-keep-alive", "30"])]
#[case::keep_alive_joined(&["--timeout-keep-alive=30"])]
fn keep_alive_flag_takes_both_spellings(#[case] arguments: &[&str]) {
    let parsed = Cli::try_parse_from(
        ["betterlite-gateway", "--config", "config.yaml"]
            .into_iter()
            .chain(arguments.iter().copied()),
    )
    .unwrap();
    assert_eq!(parsed.launch.timeout_keep_alive, Some(30_i64));
}

#[test]
fn workers_and_keep_alive_take_the_last_flag() {
    let cli = Cli::try_parse_from([
        "betterlite-gateway",
        "--config",
        "config.yaml",
        "--workers",
        "1",
        "--workers=4",
        "--timeout-keep-alive=20",
        "--timeout-keep-alive",
        "-2",
    ])
    .unwrap();
    assert_eq!(cli.launch.workers, Some(4_i64));
    assert_eq!(cli.launch.timeout_keep_alive, Some(-2_i64));
}

#[test]
fn keep_alive_flag_survives_config_load() {
    let cli = Cli::try_parse_from([
        "betterlite-gateway",
        "--config",
        "config.yaml",
        "--host",
        "127.0.0.1",
        "--port",
        "4001",
        "--timeout-keep-alive=30",
    ])
    .unwrap();
    let mut lookup = environment(&[("KEEPALIVE_TIMEOUT", "abc")]);
    let args = component_args(&cli, &mut lookup).unwrap();
    assert_eq!(args.config, cli.config.as_path());
    assert_eq!(args.host, "127.0.0.1");
    assert_eq!(args.port, 4001_u16);
    assert_eq!(args.keepalive_timeout, Some(30_i64));
    let config = ConfigLoader { lookup }.load("{}").unwrap();
    assert_eq!(
        config
            .sections
            .worker_options_reload
            .worker_options
            .timeout_keep_alive,
        args.keepalive_timeout
    );
}

#[test]
fn keep_alive_flag_preserves_config_references() {
    let cli = Cli::try_parse_from([
        "betterlite-gateway",
        "--config",
        "config.yaml",
        "--timeout-keep-alive=30",
    ])
    .unwrap();
    let mut lookup = environment(&[("KEEPALIVE_TIMEOUT", "75")]);
    let args = component_args(&cli, &mut lookup).unwrap();
    assert_eq!(args.keepalive_timeout, Some(30_i64));
    let config = ConfigLoader { lookup }
        .load("litellm_settings:\n  num_retries: os.environ/KEEPALIVE_TIMEOUT\n")
        .unwrap();
    assert_eq!(config.litellm_settings.num_retries, Some(75_u32));
}

#[rstest]
#[case::default(&[], &[], 5_i64)]
#[case::env(&[], &[("KEEPALIVE_TIMEOUT", " 75 ")], 75_i64)]
#[case::valid_env(&["--timeout-keep-alive=30"], &[("KEEPALIVE_TIMEOUT", " +075 ")], 30_i64)]
#[case::empty_env(&["--timeout-keep-alive=30"], &[("KEEPALIVE_TIMEOUT", "")], 30_i64)]
#[case::blank_env(&["--timeout-keep-alive=30"], &[("KEEPALIVE_TIMEOUT", "  ")], 30_i64)]
#[case::negative(&["--timeout-keep-alive", "-1"], &[], -1_i64)]
#[case::zero(&["--timeout-keep-alive=0"], &[], 0_i64)]
fn keep_alive_component_value(
    #[case] flags: &[&str],
    #[case] pairs: &[(&str, &str)],
    #[case] expected: i64,
) {
    let cli = Cli::try_parse_from(
        [
            "betterlite-gateway",
            "--config",
            "config.yaml",
            "--host",
            "localhost",
            "--port",
            "4000",
        ]
        .into_iter()
        .chain(flags.iter().copied()),
    )
    .unwrap();
    let mut lookup = environment(pairs);
    let args = component_args(&cli, &mut lookup).unwrap();
    assert_eq!(args.keepalive_timeout, Some(expected));
    assert_eq!(lookup, environment(pairs));
}

#[rstest]
#[case::workers_flag(Some(4_i64), &[], 4_i64)]
#[case::workers_flag_over_a_broken_variable(Some(4_i64), &[("WEB_CONCURRENCY", "x")], 4_i64)]
#[case::workers_flag_over_a_broken_uvicorn_variable(Some(4_i64), &[("UVICORN_WORKERS", "x")], 4_i64)]
#[case::workers_from_web_concurrency(None, &[("WEB_CONCURRENCY", "3")], 3_i64)]
#[case::workers_uvicorn_variable_over_a_broken_web_concurrency(None, &[("UVICORN_WORKERS", "6"), ("WEB_CONCURRENCY", "x")], 6_i64)]
#[case::workers_empty_uvicorn_variable_is_absent(None, &[("UVICORN_WORKERS", ""), ("WEB_CONCURRENCY", "3")], 3_i64)]
#[case::workers_uvicorn_variable_zero_is_one(None, &[("UVICORN_WORKERS", "0")], 1_i64)]
#[case::workers_flag_zero_is_one(Some(0_i64), &[], 1_i64)]
#[case::workers_default(None, &[], 1_i64)]
#[case::lowercase(None, &[("web_concurrency", "x")], 1_i64)]
#[case::zero(None, &[("WEB_CONCURRENCY", "0")], 1_i64)]
#[case::negative(None, &[("WEB_CONCURRENCY", " -2 ")], -2_i64)]
fn workers_resolve_flag_then_variables_then_one(
    #[case] flag: Option<i64>,
    #[case] pairs: &[(&str, &str)],
    #[case] workers: i64,
) {
    let flags = LaunchFlags {
        workers: flag,
        timeout_keep_alive: None,
    };
    assert_eq!(
        resolve(&flags, &environment(pairs)).unwrap().workers,
        workers
    );
}

#[test]
fn workers_refuse_a_bad_web_concurrency() {
    let flags = LaunchFlags {
        workers: None,
        timeout_keep_alive: None,
    };
    let refused = resolve(&flags, &environment(&[("WEB_CONCURRENCY", "x")])).unwrap_err();
    assert!(matches!(refused, LaunchError::InvalidWebConcurrency { .. }));
    assert_eq!(refused.exit_code(), ExitCode::FAILURE);
}

#[test]
fn workers_refuse_a_bad_uvicorn_variable_with_clicks_message() {
    let flags = LaunchFlags {
        workers: None,
        timeout_keep_alive: None,
    };
    let refused = resolve(&flags, &environment(&[("UVICORN_WORKERS", "x")])).unwrap_err();
    assert_eq!(
        refused.to_string(),
        "Invalid value for '--workers': 'x' is not a valid integer."
    );
    assert_eq!(refused.exit_code(), ExitCode::from(2));
}

// click converts uvicorn's command line first, then fills absent options in declaration order, --workers before --timeout-keep-alive
#[rstest]
#[case::keep_alive_on_the_command_line_before_uvicorn_workers(&[("KEEPALIVE_TIMEOUT", "abc"), ("UVICORN_WORKERS", "x")], "'--timeout-keep-alive'")]
#[case::workers_uvicorn_variable_before_the_uvicorn_keep_alive(&[("UVICORN_TIMEOUT_KEEP_ALIVE", "abc"), ("UVICORN_WORKERS", "x")], "'--workers'")]
#[case::keep_alive_uvicorn_variable_before_web_concurrency(&[("UVICORN_TIMEOUT_KEEP_ALIVE", "abc"), ("WEB_CONCURRENCY", "x")], "'--timeout-keep-alive'")]
fn keep_alive_and_workers_report_the_first_error_click_meets(
    #[case] pairs: &[(&str, &str)],
    #[case] option: &str,
) {
    let flags = LaunchFlags {
        workers: None,
        timeout_keep_alive: None,
    };
    let refused = resolve(&flags, &environment(pairs)).unwrap_err();
    assert!(
        refused
            .to_string()
            .starts_with(&format!("Invalid value for {option}:"))
    );
}
