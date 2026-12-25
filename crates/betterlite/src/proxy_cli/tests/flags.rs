use std::iter::once;
use std::path::PathBuf;

use clap::Parser as _;
use rust_decimal::Decimal;

use crate::proxy_cli::args::Cli;

const BOOL_FLAGS: [&str; 24] = [
    "--save",
    "--drop_params",
    "--use_queue",
    "--test_async",
    "--add_function_to_prompt",
    "--debug",
    "--detailed_debug",
    "--setup",
    "--version",
    "--validate_config",
    "--local",
    "--health",
    "--test",
    "--iam_token_db_auth",
    "--azure_postgresql_auth",
    "--run_gunicorn",
    "--run_hypercorn",
    "--run_granian",
    "--use_prisma_db_push",
    "--enforce_prisma_migration_check",
    "--use_v2_migration_resolver",
    "--use_legacy_migration_resolver",
    "--skip_server_startup",
    "--reload",
];

fn parse(pairs: &[(&str, &str)]) -> Cli {
    let mut argv = vec!["litellm"];
    for (flag, value) in pairs {
        argv.push(*flag);
        argv.push(*value);
    }
    Cli::try_parse_from(argv).unwrap()
}

fn counts(cli: &Cli) -> [u8; 24] {
    [
        cli.save,
        cli.drop_params,
        cli.use_queue,
        cli.test_async,
        cli.add_function_to_prompt,
        cli.debug,
        cli.detailed_debug,
        cli.setup,
        cli.version,
        cli.validate_config,
        cli.local,
        cli.health,
        cli.test,
        cli.iam_token_db_auth,
        cli.azure_postgresql_auth,
        cli.run_gunicorn,
        cli.run_hypercorn,
        cli.run_granian,
        cli.use_prisma_db_push,
        cli.enforce_prisma_migration_check,
        cli.use_v2_migration_resolver,
        cli.use_legacy_migration_resolver,
        cli.skip_server_startup,
        cli.reload,
    ]
}

#[test]
fn host_and_port_flags_keep_click_values() {
    let cli = parse(&[("--host", "127.0.0.1"), ("--port", "4001")]);
    assert_eq!(cli.host.as_deref(), Some("127.0.0.1"));
    assert_eq!(cli.port, Some(4001));
}

#[test]
fn worker_count_flags_keep_click_values() {
    let cli = parse(&[("--num_workers", "2"), ("--granian_threads", "3")]);
    assert_eq!(cli.num_workers, Some(2));
    assert_eq!(cli.granian_threads, Some(3));
}

#[test]
fn model_parameter_flags_keep_click_values() {
    let cli = parse(&[
        ("--temperature", "0.25"),
        ("--max_tokens", "10"),
        ("--request_timeout", "30"),
        ("--max_budget", "1.5"),
    ]);
    assert_eq!(cli.temperature, Some(0.25_f64));
    assert_eq!(cli.max_tokens, Some(10));
    assert_eq!(cli.request_timeout, Some(30));
    assert_eq!(cli.max_budget, Some(Decimal::new(15, 1)));
}

#[test]
fn request_limit_flags_keep_click_values() {
    let cli = parse(&[
        ("--num_requests", "4"),
        ("--keepalive_timeout", "5"),
        ("--timeout_worker_healthcheck", "6"),
    ]);
    assert_eq!(cli.num_requests, Some(4));
    assert_eq!(cli.keepalive_timeout, Some(5));
    assert_eq!(cli.timeout_worker_healthcheck, Some(6));
}

#[test]
fn restart_and_limit_flags_keep_click_values() {
    let cli = parse(&[
        ("--max_requests_before_restart", "7"),
        ("--max_requests_before_restart_jitter", "8"),
        ("--limit_concurrency", "9"),
        ("--prometheus_metrics_port", "10"),
    ]);
    assert_eq!(cli.max_requests_before_restart, Some(7));
    assert_eq!(cli.max_requests_jitter, Some(8));
    assert_eq!(cli.limit_concurrency, Some(9));
    assert_eq!(cli.prometheus_metrics_port, Some(10));
}

#[test]
fn model_identity_flags_keep_click_values() {
    let cli = parse(&[
        ("--model", "m"),
        ("--alias", "a"),
        ("--api_base", "b"),
        ("--api_version", "v"),
        ("--add_key", "k"),
        ("--headers", "{}"),
        ("--ciphers", "C"),
    ]);
    assert_eq!(cli.model.as_deref(), Some("m"));
    assert_eq!(cli.alias.as_deref(), Some("a"));
    assert_eq!(cli.api_base.as_deref(), Some("b"));
    assert_eq!(cli.api_version.as_deref(), Some("v"));
    assert_eq!(cli.add_key.as_deref(), Some("k"));
    assert_eq!(cli.headers.as_deref(), Some("{}"));
    assert_eq!(cli.ciphers.as_deref(), Some("C"));
}

#[test]
fn path_flags_keep_click_values() {
    let cli = parse(&[
        ("--config", "proxy.yaml"),
        ("--log_config", "logging.ini"),
        ("--telemetry", "true"),
        ("--ssl_keyfile_path", "key.pem"),
        ("--ssl_certfile_path", "cert.pem"),
    ]);
    assert_eq!(cli.config.as_deref(), Some("proxy.yaml"));
    assert_eq!(cli.log_config, Some(PathBuf::from("logging.ini")));
    assert_eq!(cli.telemetry, Some(true));
    assert_eq!(cli.ssl_keyfile_path, Some(PathBuf::from("key.pem")));
    assert_eq!(cli.ssl_certfile_path, Some(PathBuf::from("cert.pem")));
}

#[test]
fn positional_args_keep_click_order() {
    let cli = Cli::try_parse_from(["litellm", "xai-oauth", "login"]).unwrap();
    assert_eq!(cli.cli_args, ["xai-oauth", "login"]);
}

#[test]
fn click_bool_flags_parse() {
    let cli = Cli::try_parse_from(once("litellm").chain(BOOL_FLAGS)).unwrap();
    assert_eq!(counts(&cli), [1_u8; 24]);
}

#[test]
fn short_flags_are_the_click_ones() {
    let cli = Cli::try_parse_from(["litellm", "-m", "gpt", "-c", "config.yaml", "-v"]).unwrap();
    assert_eq!(cli.model.as_deref(), Some("gpt"));
    assert_eq!(cli.config.as_deref(), Some("config.yaml"));
    assert_eq!(cli.version, 1);
    let missing_value = Cli::try_parse_from(["litellm", "--model"]).unwrap_err();
    assert_eq!(missing_value.exit_code(), 2_i32);
    let dashed_name = Cli::try_parse_from(["litellm", "--num-workers", "2"]).unwrap_err();
    assert_eq!(dashed_name.exit_code(), 2_i32);
}

#[test]
fn absent_flags_use_the_click_defaults() {
    let cli = Cli::try_parse_from(["litellm"]).unwrap();
    assert_eq!(counts(&cli), [0_u8; 24]);
    assert_eq!(cli.host, None);
    assert_eq!(cli.port, None);
    assert_eq!(cli.num_workers, None);
    assert_eq!(cli.granian_threads, None);
    assert_eq!(cli.model, None);
    assert_eq!(cli.config, None);
    assert_eq!(cli.temperature, None);
    assert_eq!(cli.max_tokens, None);
    assert_eq!(cli.max_budget, None);
    assert_eq!(cli.num_requests, None);
    assert_eq!(cli.limit_concurrency, None);
    assert_eq!(cli.prometheus_metrics_port, None);
    assert!(cli.cli_args.is_empty());
}
