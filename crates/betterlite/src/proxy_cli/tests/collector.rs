use std::net::TcpListener;
use std::process::ExitCode;
use std::sync::Arc;

use clap::Parser as _;

use crate::collector::PendingHandler;
use crate::proxy_cli::args::{Cli, Command};

use super::doubles::Recorder;
use super::support::{run, serving_parts};

const MASTER_KEY: (&str, &str) = ("LITELLM_MASTER_KEY", "sk-test");
const SOCKET: &str = "unix:///run/collector.sock";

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
    let taken = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = taken.local_addr().unwrap().port();
    let address = format!("tcp://127.0.0.1:{port}");
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.collector_handler = Some(Arc::new(PendingHandler));
    let outcome = run(&["collector", "--address", &address], &[MASTER_KEY], &parts);
    assert_eq!(outcome.code, ExitCode::from(1));
    let bind_failure = format!("the collector address {address} could not be bound");
    assert!(outcome.stderr.contains(&bind_failure));
    let entries = recorder.entries();
    assert!(entries.iter().any(|entry| entry == "jwt_auth"));
    assert!(
        entries
            .iter()
            .any(|entry| entry == "shutdown StartShutdown")
    );
    assert!(
        !entries
            .iter()
            .any(|entry| entry.starts_with("lifespan ") || entry.starts_with("serve "))
    );
    drop(taken);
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
