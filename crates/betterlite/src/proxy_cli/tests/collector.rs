use std::fs;
use std::process::ExitCode;
use std::sync::Arc;

use betterlite_test_ports::refused_port::RefusedPort;
use clap::Parser as _;

use crate::collector::PendingHandler;
use crate::proxy_cli::args::{Cli, Command};

use super::doubles::{Recorder, RecordingTokens};
use super::support::{Outcome, run, serving_parts};

const MASTER_KEY: (&str, &str) = ("LITELLM_MASTER_KEY", "sk-test");
const SOCKET: &str = "unix:///run/collector.sock";

struct Collected {
    outcome: Outcome,
    entries: Vec<String>,
    address: String,
}

fn collect_on_a_refused_port(env: &[(&str, &str)], token_url: Option<&str>) -> Collected {
    let refused = RefusedPort::bind().unwrap();
    let address = format!("tcp://{}", refused.address);
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.collector_handler = Some(Arc::new(PendingHandler));
    if let Some(writer_url) = token_url {
        parts.tokens = Some(Arc::new(RecordingTokens {
            writer_url: writer_url.to_owned(),
            recorder: recorder.clone(),
        }));
    }
    let outcome = run(&["collector", "--address", &address], env, &parts);
    Collected {
        outcome,
        entries: recorder.entries(),
        address,
    }
}

#[test]
fn collector_address_parses() {
    let cli = Cli::try_parse_from(["litellm", "collector", "--address", SOCKET]).unwrap();
    assert!(matches!(
        &cli.command,
        Some(Command::Collector { address: Some(address) }) if address == SOCKET
    ));
    let bare = Cli::try_parse_from(["litellm", "collector"]).unwrap();
    assert!(matches!(
        &bare.command,
        Some(Command::Collector { address: None })
    ));
    let serve = Cli::try_parse_from(["litellm", "--port", "4001"]).unwrap();
    assert!(serve.command.is_none());
}

#[test]
fn collector_leaves_help_a_positional_argument() {
    let cli = Cli::try_parse_from(["litellm", "help"]).unwrap();
    assert!(cli.command.is_none());
    assert_eq!(cli.cli_args, ["help"]);
}

#[test]
fn collector_reaches_run_collector_with_the_address() {
    let collected = collect_on_a_refused_port(&[MASTER_KEY], None);
    assert_eq!(collected.outcome.code, ExitCode::from(1));
    let address = &collected.address;
    let bind_failure = format!("the collector address {address} could not be bound");
    assert!(collected.outcome.stderr.contains(&bind_failure));
    let entries = &collected.entries;
    assert!(entries.iter().any(|entry| entry == "jwt_auth"));
    // startup skips database_setup when its own environment has no DATABASE_URL, so the entry proves the URL reached it
    assert!(!entries.iter().any(|entry| entry == "database_setup"));
    assert!(
        !entries
            .iter()
            .any(|entry| entry.starts_with("shutdown ") || entry == "flush_langfuse")
    );
    assert!(
        !entries
            .iter()
            .any(|entry| entry.starts_with("lifespan ") || entry.starts_with("serve "))
    );
}

fn collect_with_config(text: &str) -> (Outcome, Vec<String>) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("collector.yaml");
    fs::write(&path, text).unwrap();
    let refused = RefusedPort::bind().unwrap();
    let address = format!("tcp://{}", refused.address);
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.collector_handler = Some(Arc::new(PendingHandler));
    let outcome = run(
        &[
            "--config",
            path.to_str().unwrap(),
            "collector",
            "--address",
            &address,
        ],
        &[],
        &parts,
    );
    (outcome, recorder.entries())
}

#[test]
fn collector_loads_its_config_without_the_database_step() {
    let (outcome, entries) = collect_with_config("general_settings:\n  master_key: sk-test\n");
    assert_eq!(outcome.code, ExitCode::FAILURE);
    assert!(
        outcome.stderr.contains("could not be bound"),
        "{}",
        outcome.stderr
    );
    assert!(entries.iter().any(|entry| entry == "jwt_auth"));
}

#[test]
fn collector_config_errors_keep_the_config_text_out_of_stderr() {
    let secret = "sk-collector-secret-must-not-be-logged";
    let (outcome, _entries) = collect_with_config(&format!(
        "general_settings:\n  master_key: {secret}\n  broken: [\n"
    ));
    assert_eq!(outcome.code, ExitCode::FAILURE);
    let stderr = &outcome.stderr;
    assert!(stderr.contains("config_file failed"), "{stderr}");
    assert!(!stderr.contains(secret), "{stderr}");
}

#[test]
fn collector_writes_discrete_database_fields_into_database_url_before_startup() {
    let collected = collect_on_a_refused_port(
        &[
            MASTER_KEY,
            ("DATABASE_HOST", "db.internal"),
            ("DATABASE_USER", "proxy"),
            ("DATABASE_PASSWORD", "secret"),
            ("DATABASE_NAME", "litellm"),
        ],
        None,
    );
    assert_eq!(
        collected
            .outcome
            .environment
            .get("DATABASE_URL")
            .map(String::as_str),
        Some("postgresql://proxy:secret@db.internal:5432/litellm?max_idle_connection_lifetime=60")
    );
    // the input environment has no DATABASE_URL, so this entry exists only if the URL was written before LifespanInputs
    assert!(
        collected
            .entries
            .iter()
            .any(|entry| entry == "database_setup")
    );
}

#[test]
fn collector_token_auth_writes_the_minted_url_before_startup() {
    let collected = collect_on_a_refused_port(
        &[MASTER_KEY, ("IAM_TOKEN_DB_AUTH", "true")],
        Some("postgresql://token@db/litellm"),
    );
    let url = collected.outcome.environment.get("DATABASE_URL");
    assert_eq!(
        url.map(String::as_str),
        Some("postgresql://token@db/litellm?max_idle_connection_lifetime=60")
    );
    let entries = &collected.entries;
    assert!(
        entries
            .iter()
            .any(|entry| entry == "tokens iam=true azure=false")
    );
    assert!(entries.iter().any(|entry| entry == "database_setup"));
}

#[test]
fn collector_token_auth_refuses_a_read_replica_host_it_cannot_mint() {
    let collected = collect_on_a_refused_port(
        &[
            MASTER_KEY,
            ("IAM_TOKEN_DB_AUTH", "true"),
            ("DATABASE_HOST_READ_REPLICA", "replica.internal"),
            ("DATABASE_USER", "proxy"),
            ("DATABASE_NAME", "litellm"),
        ],
        Some("postgresql://token@db/litellm"),
    );
    assert_eq!(collected.outcome.code, ExitCode::from(1));
    assert!(collected.outcome.stderr.contains(
        "Error: database token authentication for the read replica is configured but no implementation is installed for it"
    ));
    let environment = &collected.outcome.environment;
    assert!(!environment.contains_key("DATABASE_URL_READ_REPLICA"));
    assert!(!collected.entries.iter().any(|entry| entry == "jwt_auth"));
}

#[test]
fn collector_token_auth_keeps_a_pinned_read_replica_url() {
    let collected = collect_on_a_refused_port(
        &[
            MASTER_KEY,
            ("IAM_TOKEN_DB_AUTH", "true"),
            ("DATABASE_HOST_READ_REPLICA", "replica.internal"),
            (
                "DATABASE_URL_READ_REPLICA",
                "postgresql://reader@replica/litellm",
            ),
        ],
        Some("postgresql://token@db/litellm"),
    );
    let reader = collected
        .outcome
        .environment
        .get("DATABASE_URL_READ_REPLICA");
    assert_eq!(
        reader.map(String::as_str),
        Some("postgresql://reader@replica/litellm?max_idle_connection_lifetime=60")
    );
    assert!(collected.entries.iter().any(|entry| entry == "jwt_auth"));
}

#[test]
fn collector_token_auth_without_a_token_port_is_unavailable() {
    let collected =
        collect_on_a_refused_port(&[MASTER_KEY, ("AZURE_POSTGRESQL_AUTH", "true")], None);
    assert_eq!(collected.outcome.code, ExitCode::from(1));
    assert!(collected.outcome.stderr.contains(
        "Error: database token authentication is configured but no implementation is installed for it"
    ));
    assert!(!collected.entries.iter().any(|entry| entry == "jwt_auth"));
}

#[test]
fn collector_without_a_handler_is_unavailable() {
    let recorder = Recorder::default();
    let outcome = run(
        &["collector", "--address", "tcp://127.0.0.1:9"],
        &[MASTER_KEY],
        &serving_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(outcome.stderr.contains(
        "Error: the collector spend event handler is configured but no implementation is installed for it"
    ));
    assert!(!recorder.entries().iter().any(|entry| entry == "jwt_auth"));
}
