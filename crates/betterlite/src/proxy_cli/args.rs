use std::path::PathBuf;

use clap::builder::BoolishValueParser;
use clap::{ArgAction, Parser, Subcommand};
use rust_decimal::Decimal;

// click flags are counted because the workspace caps a struct at two bool fields; any count above zero is true
#[derive(Debug, Parser)]
#[command(
    name = "litellm",
    disable_version_flag = true,
    disable_help_subcommand = true,
    rename_all = "snake_case"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
    #[arg(long)]
    pub host: Option<String>,
    #[arg(long)]
    pub port: Option<u16>,
    #[arg(long)]
    pub num_workers: Option<u32>,
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    pub granian_threads: Option<u32>,
    #[arg(short = 'm', long)]
    pub model: Option<String>,
    #[arg(long)]
    pub alias: Option<String>,
    #[arg(long)]
    pub api_base: Option<String>,
    #[arg(long)]
    pub api_version: Option<String>,
    #[arg(long)]
    pub add_key: Option<String>,
    #[arg(long)]
    pub headers: Option<String>,
    #[arg(long)]
    pub temperature: Option<f64>,
    #[arg(long)]
    pub max_tokens: Option<i64>,
    #[arg(long)]
    pub request_timeout: Option<i64>,
    #[arg(long)]
    pub max_budget: Option<Decimal>,
    #[arg(long)]
    pub num_requests: Option<i64>,
    #[arg(long, action = ArgAction::Count)]
    pub save: u8,
    #[arg(long, action = ArgAction::Count)]
    pub drop_params: u8,
    #[arg(long, action = ArgAction::Count)]
    pub use_queue: u8,
    #[arg(long, action = ArgAction::Count)]
    pub test_async: u8,
    #[arg(long, action = ArgAction::Count)]
    pub add_function_to_prompt: u8,
    #[arg(long, action = ArgAction::Count)]
    pub debug: u8,
    #[arg(long, action = ArgAction::Count)]
    pub detailed_debug: u8,
    #[arg(long, action = ArgAction::Count)]
    pub setup: u8,
    #[arg(short = 'v', long, action = ArgAction::Count)]
    pub version: u8,
    #[arg(short = 'c', long)]
    pub config: Option<String>,
    #[arg(long)]
    pub log_config: Option<PathBuf>,
    #[arg(long, hide = true, value_parser = BoolishValueParser::new())]
    pub telemetry: Option<bool>,
    #[arg(long, action = ArgAction::Count)]
    pub validate_config: u8,
    #[arg(long, action = ArgAction::Count)]
    pub local: u8,
    #[arg(long, action = ArgAction::Count)]
    pub health: u8,
    #[arg(long, action = ArgAction::Count)]
    pub test: u8,
    #[arg(long, action = ArgAction::Count)]
    pub iam_token_db_auth: u8,
    #[arg(long, action = ArgAction::Count)]
    pub azure_postgresql_auth: u8,
    #[arg(long, action = ArgAction::Count)]
    pub run_gunicorn: u8,
    #[arg(long, action = ArgAction::Count)]
    pub run_hypercorn: u8,
    #[arg(long, action = ArgAction::Count)]
    pub run_granian: u8,
    #[arg(long)]
    pub ciphers: Option<String>,
    #[arg(long)]
    pub ssl_keyfile_path: Option<PathBuf>,
    #[arg(long)]
    pub ssl_certfile_path: Option<PathBuf>,
    #[arg(long, action = ArgAction::Count)]
    pub use_prisma_db_push: u8,
    #[arg(long, hide = true, action = ArgAction::Count)]
    pub enforce_prisma_migration_check: u8,
    #[arg(long, action = ArgAction::Count)]
    pub use_v2_migration_resolver: u8,
    #[arg(long, action = ArgAction::Count)]
    pub use_legacy_migration_resolver: u8,
    #[arg(long, action = ArgAction::Count)]
    pub skip_server_startup: u8,
    #[arg(long, action = ArgAction::Count)]
    pub reload: u8,
    #[arg(long, allow_negative_numbers = true)]
    pub keepalive_timeout: Option<i64>,
    #[arg(long)]
    pub timeout_worker_healthcheck: Option<i64>,
    #[arg(long, allow_negative_numbers = true)]
    pub max_requests_before_restart: Option<i64>,
    #[arg(
        long = "max_requests_before_restart_jitter",
        allow_negative_numbers = true
    )]
    pub max_requests_jitter: Option<i64>,
    #[arg(long, value_parser = clap::value_parser!(i64).range(1..))]
    pub limit_concurrency: Option<i64>,
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    pub prometheus_metrics_port: Option<u16>,
    #[arg(value_name = "CLI_ARGS")]
    pub cli_args: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    Collector {
        #[arg(long)]
        address: Option<String>,
    },
}
