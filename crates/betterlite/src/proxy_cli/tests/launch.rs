use std::collections::BTreeMap;
use std::fs;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use rand::SeedableRng as _;
use rand::rngs::StdRng;

use crate::lifespan::ports::{ProxyServe, RealProxyServe};
use crate::proxy_cli::deps::{CliParts, production_parts};

use super::doubles::{
    Recorder, RecordingBackends, RecordingKms, RecordingMetrics, RecordingProber,
};
use super::support::{empty_parts, positions, run, serving_parts};

const FALLBACK_LOW: u16 = 1_024;
const FALLBACK_HIGH: u16 = 49_152;

fn busy_parts(recorder: &Recorder, seed: u64) -> CliParts {
    let mut parts = serving_parts(recorder);
    parts.prober = Some(Arc::new(RecordingProber {
        busy: true,
        recorder: recorder.clone(),
    }));
    parts.random = Some(Arc::new(Mutex::new(StdRng::seed_from_u64(seed))));
    parts
}

fn lifespan_entry(entries: &[String]) -> &str {
    entries
        .iter()
        .find(|entry| entry.starts_with("lifespan "))
        .expect("the injected lifespan runner ran")
}

fn lifespan_port(entries: &[String]) -> u16 {
    let entry = lifespan_entry(entries);
    let host_port = entry.split_whitespace().nth(1).unwrap();
    host_port
        .rsplit(':')
        .next()
        .unwrap()
        .parse::<u16>()
        .unwrap()
}

fn assert_worker_settings_environment(environment: &BTreeMap<String, String>) {
    assert_eq!(environment.get("HOST").map(String::as_str), Some("0.0.0.0"));
    assert_eq!(environment.get("PORT").map(String::as_str), Some("4000"));
    assert_eq!(
        environment.get("KEEPALIVE_TIMEOUT").map(String::as_str),
        Some("5")
    );
    assert_eq!(
        environment
            .get("TIMEOUT_WORKER_HEALTHCHECK")
            .map(String::as_str),
        Some("7")
    );
    assert_eq!(
        environment
            .get("MAX_REQUESTS_BEFORE_RESTART")
            .map(String::as_str),
        Some("10")
    );
    assert_eq!(
        environment
            .get("MAX_REQUESTS_BEFORE_RESTART_JITTER")
            .map(String::as_str),
        Some("2")
    );
}

#[test]
fn a_free_default_port_is_kept() {
    let recorder = Recorder::default();
    let outcome = run(&[], &[], &serving_parts(&recorder));
    assert_eq!(outcome.code, ExitCode::from(0));
    assert_eq!(lifespan_port(&recorder.entries()), 4_000);
    assert!(positions(&recorder.entries(), "probe 4000").is_some());
}

#[test]
fn the_injected_generator_picks_the_fallback_port_repeatably() {
    let first = Recorder::default();
    let first_outcome = run(&[], &[], &busy_parts(&first, 17));
    assert_eq!(first_outcome.code, ExitCode::from(0));
    let second = Recorder::default();
    let second_outcome = run(&[], &[], &busy_parts(&second, 17));
    assert_eq!(second_outcome.code, ExitCode::from(0));
    let first_entries = first.entries();
    let port = lifespan_port(&first_entries);
    assert_eq!(port, lifespan_port(&second.entries()));
    assert!((FALLBACK_LOW..=FALLBACK_HIGH).contains(&port));
    assert!(positions(&first.entries(), "probe 4000").is_some());
}

#[test]
fn the_num_workers_flag_wins_over_the_environment() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--num_workers", "4", "--skip_server_startup"],
        &[("NUM_WORKERS", "3")],
        &serving_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert_eq!(
        outcome.environment.get("NUM_WORKERS").map(String::as_str),
        Some("4")
    );
}

#[test]
fn the_num_workers_environment_variable_is_used_without_the_flag() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--skip_server_startup"],
        &[("NUM_WORKERS", "2")],
        &serving_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert_eq!(
        outcome.environment.get("NUM_WORKERS").map(String::as_str),
        Some("2")
    );
}

#[test]
fn the_default_num_workers_variable_is_the_last_fallback() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--skip_server_startup"],
        &[("DEFAULT_NUM_WORKERS_LITELLM_PROXY", "6")],
        &serving_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert_eq!(
        outcome.environment.get("NUM_WORKERS").map(String::as_str),
        Some("6")
    );
}

#[test]
fn the_num_workers_environment_variable_beats_the_default_variable() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--skip_server_startup"],
        &[
            ("NUM_WORKERS", "2"),
            ("DEFAULT_NUM_WORKERS_LITELLM_PROXY", "6"),
        ],
        &serving_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert_eq!(
        outcome.environment.get("NUM_WORKERS").map(String::as_str),
        Some("2")
    );
}

#[test]
fn the_metrics_process_runs_with_the_prepared_directory() {
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.metrics = Some(Arc::new(RecordingMetrics {
        pid: 77,
        recorder: recorder.clone(),
    }));
    let outcome = run(&["--prometheus_metrics_port", "9000"], &[], &parts);
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(
        outcome
            .output
            .contains("LiteLLM: Auto-created PROMETHEUS_MULTIPROC_DIR=")
    );
    assert!(
        outcome
            .output
            .contains("LiteLLM: Serving Prometheus metrics on 0.0.0.0:9000/metrics (pid 77)")
    );
    let directory = outcome
        .environment
        .get("PROMETHEUS_MULTIPROC_DIR")
        .expect("the directory is exported");
    let entry = format!("metrics 0.0.0.0:9000 {directory}");
    assert!(positions(&recorder.entries(), &entry).is_some());
}

#[test]
fn a_configured_metrics_port_needs_the_metrics_part() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--prometheus_metrics_port", "9000"],
        &[],
        &serving_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(outcome.stderr.contains("the Prometheus metrics server"));
}

#[test]
fn config_resolves_references_after_environment_decryption() {
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.kms = Some(Arc::new(RecordingKms {
        decrypted: BTreeMap::from([("DECRYPTED_KEY".to_owned(), "test-master".to_owned())]),
        recorder: recorder.clone(),
    }));
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.yaml");
    fs::write(
        &path,
        "general_settings:\n  master_key: os.environ/DECRYPTED_KEY\n",
    )
    .unwrap();
    let outcome = run(
        &["--config", path.to_str().unwrap(), "--skip_server_startup"],
        &[("USE_AWS_KMS", "True")],
        &parts,
    );
    assert_eq!(outcome.code, ExitCode::SUCCESS, "{}", outcome.stderr);
    assert!(positions(&recorder.entries(), "kms ").is_some());
}

#[test]
fn config_errors_already_logged_do_not_print_the_raw_error() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("broken.yaml");
    fs::write(
        &path,
        "general_settings:\n  master_key: secret\n  broken: [\n",
    )
    .unwrap();
    let outcome = run(&["--config", path.to_str().unwrap()], &[], &empty_parts());
    assert_eq!(outcome.code, ExitCode::FAILURE);
    assert!(outcome.stderr.is_empty());
}

#[test]
fn prometheus_callbacks_alone_prepare_the_directory_for_workers() {
    let recorder = Recorder::default();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.yaml");
    fs::write(
        &path,
        "general_settings:\n  master_key: sk-test\nlitellm_settings:\n  callbacks: [\"prometheus\"]\n",
    )
    .unwrap();
    let outcome = run(
        &[
            "--config",
            path.to_str().unwrap(),
            "--num_workers",
            "2",
            "--skip_server_startup",
        ],
        &[],
        &serving_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(
        outcome
            .output
            .contains("LiteLLM: Auto-created PROMETHEUS_MULTIPROC_DIR=")
    );
    assert!(outcome.environment.contains_key("PROMETHEUS_MULTIPROC_DIR"));
}

#[test]
fn granian_plans_carry_the_runtime_threads() {
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.backends = Some(Arc::new(RecordingBackends {
        recorder: recorder.clone(),
    }));
    let outcome = run(&["--run_granian", "--granian_threads", "2"], &[], &parts);
    assert_eq!(outcome.code, ExitCode::from(0));
    let entry = recorder
        .entries()
        .into_iter()
        .find(|entry| entry.starts_with("backend "))
        .expect("the alternate launcher ran");
    assert!(entry.contains("backend Granian"), "{entry}");
    assert!(entry.contains("bind=0.0.0.0:4000"), "{entry}");
    assert!(entry.contains("workers=1"), "{entry}");
    assert!(entry.contains("tls=false"), "{entry}");
    assert!(entry.contains("runtime=Some(2)"), "{entry}");
    assert!(entry.contains("requests=None"), "{entry}");
}

#[test]
fn gunicorn_wins_when_several_backends_are_set() {
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.backends = Some(Arc::new(RecordingBackends {
        recorder: recorder.clone(),
    }));
    let outcome = run(
        &["--run_granian", "--run_hypercorn", "--run_gunicorn"],
        &[],
        &parts,
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    let entry = recorder
        .entries()
        .into_iter()
        .find(|entry| entry.starts_with("backend "))
        .expect("the alternate launcher ran");
    assert!(entry.contains("backend Gunicorn"), "{entry}");
}

#[test]
fn alternate_launchers_reject_multiple_workers() {
    let recorder = Recorder::default();
    let mut parts = serving_parts(&recorder);
    parts.backends = Some(Arc::new(RecordingBackends {
        recorder: recorder.clone(),
    }));
    let outcome = run(&["--run_gunicorn", "--num_workers", "2"], &[], &parts);
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .stderr
            .contains("multi-worker and process-fork launch modes are unsupported")
    );
    assert!(positions(&recorder.entries(), "backend ").is_none());
}

#[test]
fn alternate_launchers_need_their_part() {
    let recorder = Recorder::default();
    let outcome = run(&["--run_hypercorn"], &[], &serving_parts(&recorder));
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(outcome.stderr.contains("the alternate server launchers"));
}

#[test]
fn ssl_paths_are_announced_before_serving() {
    let recorder = Recorder::default();
    let outcome = run(
        &[
            "--ssl_certfile_path",
            "cert.pem",
            "--ssl_keyfile_path",
            "key.pem",
        ],
        &[],
        &serving_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(
        outcome
            .output
            .contains("LiteLLM Proxy: Using SSL with certfile: cert.pem and keyfile: key.pem\n\n")
    );
    assert_eq!(lifespan_port(&recorder.entries()), 4_000);
}

#[test]
fn worker_options_come_from_flags() {
    let recorder = Recorder::default();
    let outcome = run(
        &[
            "--keepalive_timeout",
            "5",
            "--timeout_worker_healthcheck",
            "7",
            "--max_requests_before_restart",
            "10",
            "--max_requests_before_restart_jitter",
            "2",
        ],
        &[],
        &serving_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    let entries = recorder.entries();
    let entry = lifespan_entry(&entries);
    assert!(entry.contains("keepalive=Some(5)"), "{entry}");
    assert!(entry.contains("healthcheck=Some(7)"), "{entry}");
    assert!(entry.contains("requests=Some(10)"), "{entry}");
    assert!(entry.contains("jitter=Some(2)"), "{entry}");
    assert_worker_settings_environment(&outcome.environment);
    assert!(
        outcome
            .output
            .contains("--timeout_worker_healthcheck is not supported")
    );
}

#[test]
fn worker_options_fall_back_to_the_environment() {
    let recorder = Recorder::default();
    let outcome = run(
        &[],
        &[
            ("KEEPALIVE_TIMEOUT", "3"),
            ("TIMEOUT_WORKER_HEALTHCHECK", "4"),
            ("MAX_REQUESTS_BEFORE_RESTART_JITTER", "2"),
        ],
        &serving_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    let entries = recorder.entries();
    let entry = lifespan_entry(&entries);
    assert!(entry.contains("keepalive=Some(3)"), "{entry}");
    assert!(entry.contains("healthcheck=Some(4)"), "{entry}");
    assert!(entry.contains("requests=None"), "{entry}");
    assert!(entry.contains("jitter=None"), "{entry}");
    assert_eq!(
        outcome
            .environment
            .get("MAX_REQUESTS_BEFORE_RESTART")
            .map(String::as_str),
        Some("")
    );
    assert!(outcome.output.contains(
        "--max_requests_before_restart_jitter has no effect without --max_requests_before_restart"
    ));
}

#[test]
fn reload_turns_on_the_dev_env_variable() {
    let recorder = Recorder::default();
    let outcome = run(&["--reload"], &[], &serving_parts(&recorder));
    assert_eq!(outcome.code, ExitCode::from(0));
    assert_eq!(
        outcome
            .environment
            .get("LITELLM_DEV_ENV_HOT_RELOAD")
            .map(String::as_str),
        Some("True")
    );
}

#[test]
fn serving_needs_the_lifecycle_parts() {
    let recorder = Recorder::default();
    let mut parts = empty_parts();
    parts.prober = Some(Arc::new(RecordingProber {
        busy: false,
        recorder,
    }));
    let outcome = run(&[], &[], &parts);
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .stderr
            .contains("the proxy startup, shutdown or serve part")
    );
}

#[test]
fn production_parts_hold_the_lifespan_steps_and_the_given_serve() {
    let serve: Arc<dyn ProxyServe> = Arc::new(RealProxyServe);
    let parts = production_parts(Arc::clone(&serve));
    assert!(Arc::ptr_eq(parts.serve.as_ref().unwrap(), &serve));
    assert!(parts.backends.is_some());
    assert!(parts.startup.is_some());
    assert!(parts.shutdown.is_some());
    assert!(parts.tokens.is_some());
    assert!(parts.collector_handler.is_some());
    assert!(parts.lifespan.is_none());
    assert!(parts.database.is_none());
}
