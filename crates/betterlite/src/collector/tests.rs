#![cfg(test)]

use std::collections::BTreeMap;
use std::fs::write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_config::collector::{AddressError, CollectorAddress};
use betterlite_db::database_tls::pool_policy::{BINARY_ENV, MAX_CLIENT_CONN_ENV, PORT_ENV};
use betterlite_server_ops::collector::server::{
    CollectorReport, SpendEventError, SpendEventHandler,
};
use clap::Parser as _;
use clap::error::ErrorKind;
use rstest::rstest;
use secrecy::ExposeSecret as _;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt as _;
use tokio::net::UnixStream;
use tokio::sync::Notify;
use tokio::time::timeout;
use tracing_subscriber::filter::LevelFilter;

use super::{
    BootstrapError, Cli, CollectorBootstrap, CollectorLifecycle, CollectorRunError, Invocation,
    LifecycleError, PendingHandler, PendingLifecycle, environment_log_level, invocation,
    missing_config_error, run_collector, stop_signal,
};

fn environment(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect()
}

fn bootstrap_for(pairs: &[(&str, &str)], address: &str) -> CollectorBootstrap {
    CollectorBootstrap::load(&environment(pairs), Some(address)).unwrap()
}

fn socket_in(directory: &TempDir) -> String {
    format!("unix://{}/collector.sock", directory.path().display())
}

struct Recorder {
    calls: Mutex<Vec<&'static str>>,
    fail_startup: bool,
    fail_shutdown: bool,
}

struct RecordingLifecycle {
    recorder: Arc<Recorder>,
}

#[derive(Debug, thiserror::Error)]
#[error("startup failed")]
struct StartupFailed;

#[derive(Debug, thiserror::Error)]
#[error("shutdown failed")]
struct ShutdownFailed;

fn startup_failure() -> LifecycleError {
    LifecycleError::Startup {
        source: Box::new(StartupFailed),
    }
}

fn shutdown_failure() -> LifecycleError {
    LifecycleError::Shutdown {
        source: Box::new(ShutdownFailed),
    }
}

impl RecordingLifecycle {
    fn step(
        &self,
        call: &'static str,
        failure: Option<LifecycleError>,
    ) -> Result<(), LifecycleError> {
        self.recorder.calls.lock().unwrap().push(call);
        failure.map_or(Ok(()), Err)
    }
}

#[async_trait]
impl CollectorLifecycle for RecordingLifecycle {
    async fn startup(&mut self) -> Result<(), LifecycleError> {
        self.step(
            "startup",
            self.recorder.fail_startup.then_some(startup_failure()),
        )
    }

    async fn shutdown(&mut self) -> Result<(), LifecycleError> {
        self.step(
            "shutdown",
            self.recorder.fail_shutdown.then_some(shutdown_failure()),
        )
    }
}

#[derive(Clone, Copy)]
enum Failure {
    Nothing,
    Startup,
    Shutdown,
}

fn recorder(failure: Failure) -> (RecordingLifecycle, Arc<Recorder>) {
    let recorder = Arc::new(Recorder {
        calls: Mutex::new(Vec::new()),
        fail_startup: matches!(failure, Failure::Startup),
        fail_shutdown: matches!(failure, Failure::Shutdown),
    });
    (
        RecordingLifecycle {
            recorder: Arc::clone(&recorder),
        },
        recorder,
    )
}

struct RecordingHandler {
    lines: Mutex<Vec<Vec<u8>>>,
    received: Notify,
}

impl RecordingHandler {
    fn new() -> Self {
        Self {
            lines: Mutex::new(Vec::new()),
            received: Notify::new(),
        }
    }
}

#[async_trait]
impl SpendEventHandler for RecordingHandler {
    async fn handle(&self, line: Vec<u8>) -> Result<(), SpendEventError> {
        self.lines.lock().unwrap().push(line);
        self.received.notify_one();
        Ok(())
    }
}

fn handler() -> Arc<dyn SpendEventHandler> {
    Arc::new(RecordingHandler::new())
}

#[test]
fn a_bare_invocation_asks_for_the_config() {
    let cli = Cli::try_parse_from(["betterlite"]).unwrap();
    assert_eq!(invocation(cli), Invocation::MissingConfig);
}

#[test]
fn the_config_flag_selects_the_server() {
    let cli = Cli::try_parse_from([
        "betterlite",
        "--config",
        "config.yaml",
        "--host",
        "127.0.0.1",
        "--port",
        "5000",
    ])
    .unwrap();
    assert_eq!(
        invocation(cli),
        Invocation::Serve {
            config: PathBuf::from("config.yaml"),
            host: "127.0.0.1".to_owned(),
            port: 5000,
        }
    );
}

#[test]
fn the_collector_subcommand_takes_an_optional_address() {
    let cli = Cli::try_parse_from(["betterlite", "collector"]).unwrap();
    assert_eq!(invocation(cli), Invocation::Collector { address: None });
    let address_cli = Cli::try_parse_from([
        "betterlite",
        "collector",
        "--address",
        "unix:///run/collector.sock",
    ])
    .unwrap();
    assert_eq!(
        invocation(address_cli),
        Invocation::Collector {
            address: Some("unix:///run/collector.sock".to_owned()),
        }
    );
}

#[test]
fn the_collector_subcommand_rejects_server_flags() {
    let error =
        Cli::try_parse_from(["betterlite", "collector", "--host", "127.0.0.1"]).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::UnknownArgument);
}

#[test]
fn the_missing_config_error_is_a_missing_argument() {
    let error = missing_config_error();
    assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
    assert!(error.to_string().contains("--config <CONFIG>"));
}

#[rstest]
#[case::debug("debug", Some(LevelFilter::DEBUG))]
#[case::info("INFO", Some(LevelFilter::INFO))]
#[case::warning("warning", Some(LevelFilter::WARN))]
#[case::warn("warn", Some(LevelFilter::WARN))]
#[case::error("error", Some(LevelFilter::ERROR))]
#[case::fatal("fatal", Some(LevelFilter::ERROR))]
#[case::critical("critical", Some(LevelFilter::ERROR))]
#[case::notset("NOTSET", None)]
fn every_recognized_log_level_becomes_a_filter(
    #[case] raw: &str,
    #[case] filter: Option<LevelFilter>,
) {
    let level = environment_log_level(&environment(&[("LITELLM_LOG", raw)]));
    assert_eq!(level, filter, "LITELLM_LOG={raw}");
}

#[test]
fn an_unknown_or_empty_log_level_changes_nothing() {
    assert_eq!(
        environment_log_level(&environment(&[("LITELLM_LOG", "trace")])),
        None
    );
    assert_eq!(
        environment_log_level(&environment(&[("LITELLM_LOG", "")])),
        None
    );
    assert_eq!(environment_log_level(&environment(&[])), None);
}

#[test]
fn the_job_role_defaults_to_collector() {
    let loaded = bootstrap_for(&[], "unix:///run/collector.sock");
    assert_eq!(loaded.settings.job_role.as_deref(), Some("collector"));
}

#[test]
fn a_configured_job_role_is_retained() {
    let loaded = bootstrap_for(
        &[("LITELLM_JOB_ROLE", "proxy")],
        "unix:///run/collector.sock",
    );
    assert_eq!(loaded.settings.job_role.as_deref(), Some("proxy"));
}

#[test]
fn an_empty_job_role_counts_as_unset() {
    let loaded = bootstrap_for(&[("LITELLM_JOB_ROLE", "")], "unix:///run/collector.sock");
    assert_eq!(loaded.settings.job_role.as_deref(), Some("collector"));
}

#[test]
fn the_address_override_wins_over_the_settings_address() {
    let loaded = bootstrap_for(
        &[("LITELLM_COLLECTOR_ADDRESS", "unix:///run/settings.sock")],
        "tcp://127.0.0.1:9999",
    );
    assert_eq!(
        loaded.address,
        CollectorAddress::Tcp {
            host: "127.0.0.1".to_owned(),
            port: 9999,
        }
    );
}

#[test]
fn the_settings_address_is_used_without_an_override() {
    let loaded = CollectorBootstrap::load(
        &environment(&[("LITELLM_COLLECTOR_ADDRESS", "unix:///run/settings.sock")]),
        None,
    )
    .unwrap();
    assert_eq!(
        loaded.address,
        CollectorAddress::Unix {
            path: "/run/settings.sock".to_owned(),
        }
    );
}

#[test]
fn a_remote_tcp_address_is_rejected() {
    let error =
        CollectorBootstrap::load(&environment(&[]), Some("tcp://10.1.2.3:4000")).unwrap_err();
    assert!(matches!(
        error,
        BootstrapError::Address(AddressError::RemoteHost)
    ));
}

#[test]
fn the_drain_timeout_comes_from_the_collector_settings() {
    let loaded = bootstrap_for(
        &[("LITELLM_COLLECTOR_DRAIN_TIMEOUT_SECONDS", "2.5")],
        "unix:///run/collector.sock",
    );
    assert_eq!(loaded.drain_timeout, Duration::from_millis(2500));
}

#[test]
fn discrete_database_fields_build_the_writer_url() {
    let loaded = bootstrap_for(
        &[
            ("DATABASE_HOST", "db.internal"),
            ("DATABASE_USER", "proxy"),
            ("DATABASE_PASSWORD", "secret"),
            ("DATABASE_NAME", "litellm"),
        ],
        "unix:///run/collector.sock",
    );
    assert_eq!(
        loaded.writer_url.as_ref().unwrap().expose_secret(),
        "postgresql://proxy:secret@db.internal:5432/litellm"
    );
}

#[test]
fn an_existing_database_url_is_kept_as_it_is() {
    let loaded = bootstrap_for(
        &[
            ("DATABASE_URL", "postgresql://pinned:secret@db/litellm"),
            ("DATABASE_HOST", "ignored.internal"),
        ],
        "unix:///run/collector.sock",
    );
    assert!(loaded.writer_url.is_none());
    assert_eq!(
        loaded
            .database
            .database_url
            .as_ref()
            .unwrap()
            .expose_secret(),
        "postgresql://pinned:secret@db/litellm"
    );
}

#[rstest]
#[case::iam("IAM_TOKEN_DB_AUTH")]
#[case::azure("AZURE_POSTGRESQL_AUTH")]
fn token_authentication_skips_the_password_url(#[case] flag: &str) {
    let loaded = bootstrap_for(
        &[
            (flag, "true"),
            ("DATABASE_HOST", "db.internal"),
            ("DATABASE_USER", "proxy"),
            ("DATABASE_NAME", "litellm"),
        ],
        "unix:///run/collector.sock",
    );
    assert!(loaded.writer_url.is_none(), "{flag}");
}

#[test]
fn missing_database_fields_leave_no_writer_url() {
    let loaded = bootstrap_for(&[], "unix:///run/collector.sock");
    assert!(loaded.writer_url.is_none());
}

#[test]
fn the_pool_settings_default_to_a_disabled_pooler() {
    let loaded = bootstrap_for(&[], "unix:///run/collector.sock");
    assert!(!loaded.pool.settings.enabled);
    assert!(loaded.pool.ignored.is_empty());
}

#[test]
fn the_configured_pool_is_carried_with_its_ignored_settings() {
    let loaded = bootstrap_for(
        &[
            ("LITELLM_PGBOUNCER_ENABLED", "true"),
            ("LITELLM_PGBOUNCER_PORT", "7000"),
            ("LITELLM_PGBOUNCER_MAX_DB_CONNECTIONS", "5"),
            ("LITELLM_PGBOUNCER_MAX_CLIENT_CONN", "50"),
            ("LITELLM_PGBOUNCER_BINARY", "pg2"),
        ],
        "unix:///run/collector.sock",
    );
    assert!(loaded.pool.settings.enabled);
    assert_eq!(loaded.pool.settings.port, 7000);
    assert_eq!(loaded.pool.settings.max_db_connections, 5);
    assert_eq!(loaded.pool.settings.max_client_conn, 50);
    assert_eq!(loaded.pool.settings.binary, "pg2");
    assert_eq!(
        loaded.pool.ignored,
        [PORT_ENV, MAX_CLIENT_CONN_ENV, BINARY_ENV]
    );
}

#[tokio::test]
async fn startup_runs_before_the_listen_and_shutdown_after_the_drain() {
    let directory = TempDir::new().unwrap();
    let bootstrap = bootstrap_for(&[], &socket_in(&directory));
    let (mut lifecycle, recorder) = recorder(Failure::Nothing);
    let report = run_collector(&mut lifecycle, handler(), &bootstrap, async {})
        .await
        .unwrap();
    assert_eq!(
        report,
        CollectorReport {
            received: 0,
            handled: 0,
            failed: 0,
            cut: 0,
        }
    );
    assert_eq!(*recorder.calls.lock().unwrap(), ["startup", "shutdown"]);
    assert!(directory.path().join("collector.sock").exists());
}

#[tokio::test]
async fn a_startup_failure_prevents_the_listener_binding() {
    let directory = TempDir::new().unwrap();
    let bootstrap = bootstrap_for(&[], &socket_in(&directory));
    let (mut lifecycle, recorder) = recorder(Failure::Startup);
    let error = run_collector(&mut lifecycle, handler(), &bootstrap, async {})
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CollectorRunError::Lifecycle(LifecycleError::Startup { .. })
    ));
    assert_eq!(*recorder.calls.lock().unwrap(), ["startup"]);
    assert!(!directory.path().join("collector.sock").exists());
}

#[tokio::test]
async fn the_shutdown_runs_when_the_listener_cannot_bind() {
    let directory = TempDir::new().unwrap();
    let blocker = directory.path().join("blocked");
    write(&blocker, b"x").unwrap();
    let address = format!("unix://{}/socket", blocker.display());
    let bootstrap = bootstrap_for(&[], &address);
    let (mut lifecycle, recorder) = recorder(Failure::Nothing);
    let error = run_collector(&mut lifecycle, handler(), &bootstrap, async {})
        .await
        .unwrap_err();
    assert!(matches!(error, CollectorRunError::Consumer(_)));
    assert_eq!(*recorder.calls.lock().unwrap(), ["startup", "shutdown"]);
}

#[tokio::test]
async fn a_shutdown_failure_is_returned_after_a_served_run() {
    let directory = TempDir::new().unwrap();
    let bootstrap = bootstrap_for(&[], &socket_in(&directory));
    let (mut lifecycle, recorder) = recorder(Failure::Shutdown);
    let error = run_collector(&mut lifecycle, handler(), &bootstrap, async {})
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CollectorRunError::Lifecycle(LifecycleError::Shutdown { .. })
    ));
    assert_eq!(*recorder.calls.lock().unwrap(), ["startup", "shutdown"]);
}

#[tokio::test]
async fn a_complete_line_reaches_the_handler_and_is_counted() {
    let directory = TempDir::new().unwrap();
    let address = socket_in(&directory);
    let bootstrap = bootstrap_for(&[], &address);
    let path = format!("{}/collector.sock", directory.path().display());
    let handler = Arc::new(RecordingHandler::new());
    let stop = async {
        let mut stream = UnixStream::connect(&path).await.unwrap();
        stream.write_all(b"{\"records\":[]}\n").await.unwrap();
        stream.shutdown().await.unwrap();
        handler.received.notified().await;
    };
    let served: Arc<dyn SpendEventHandler> = Arc::<RecordingHandler>::clone(&handler);
    let (mut lifecycle, recorder) = recorder(Failure::Nothing);
    let report = run_collector(&mut lifecycle, served, &bootstrap, stop)
        .await
        .unwrap();
    assert_eq!(
        report,
        CollectorReport {
            received: 1,
            handled: 1,
            failed: 0,
            cut: 0,
        }
    );
    assert_eq!(
        *handler.lines.lock().unwrap(),
        [b"{\"records\":[]}".to_vec()]
    );
    assert_eq!(*recorder.calls.lock().unwrap(), ["startup", "shutdown"]);
}

#[tokio::test]
async fn the_pending_lifecycle_refuses_to_start_and_stops_cleanly() {
    let mut lifecycle = PendingLifecycle;
    let error = lifecycle.startup().await.unwrap_err();
    assert!(matches!(error, LifecycleError::Startup { .. }));
    lifecycle.shutdown().await.unwrap();
}

#[tokio::test]
async fn the_pending_handler_fails_every_event() {
    let error = PendingHandler.handle(b"{}".to_vec()).await.unwrap_err();
    assert_eq!(
        error,
        SpendEventError::Failed {
            message: "the spend event handler is not installed yet (B069)".to_owned(),
        }
    );
}

#[tokio::test]
async fn the_stop_signal_waits_until_a_signal_arrives() {
    let pending = timeout(Duration::from_millis(50), stop_signal()).await;
    pending.expect_err("no stop signal was sent");
}
