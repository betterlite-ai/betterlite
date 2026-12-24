use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use serde_json::Number;

use betterlite_db::database_urls::settings::IAM_TOKEN_DB_AUTH_ENV_VAR;

use crate::proxy_cli::deps::CliParts;

use super::doubles::{
    FakeDatabase, MigrationOutcome, Recorder, RecordingDatabaseFactory, RecordingHealth,
    RecordingKms, RecordingProber, RecordingProcesses, RecordingTokens, RecordingXaiLogin,
};
use super::support::{empty_parts, positions, run};

const DATABASE_URL: &str = "postgresql://user:secret@localhost:5432/proxy";
const SKIP_MESSAGE: &str = "LiteLLM: Setup complete. Skipping server startup as requested.";
const CONFIG_FILE: &str = "general_settings:\n  master_key: sk-test\n";
const MODEL_ARGS: [(&str, &str); 8] = [
    ("--model", "m"),
    ("--alias", "a"),
    ("--api_base", "b"),
    ("--api_version", "v"),
    ("--temperature", "0.5"),
    ("--max_tokens", "7"),
    ("--request_timeout", "30"),
    ("--max_budget", "2.5"),
];

fn value_argv(pairs: &[(&'static str, &'static str)]) -> Vec<&'static str> {
    let mut argv = Vec::new();
    for (flag, value) in pairs {
        argv.push(*flag);
        argv.push(*value);
    }
    argv
}

#[derive(serde::Deserialize)]
#[serde(transparent)]
struct Flag(bool);

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkerConfigView {
    model: Option<String>,
    alias: Option<String>,
    api_base: Option<String>,
    api_version: String,
    debug: Flag,
    detailed_debug: Flag,
    temperature: Option<f64>,
    max_tokens: Option<i64>,
    request_timeout: Option<i64>,
    max_budget: Option<Number>,
    drop_params: Flag,
    add_function_to_prompt: Flag,
    headers: Option<BTreeMap<String, String>>,
    save: Flag,
    config: Option<String>,
    use_queue: Flag,
}

fn skipping_parts(recorder: &Recorder) -> CliParts {
    let mut parts = empty_parts();
    parts.prober = Some(Arc::new(RecordingProber {
        busy: false,
        recorder: recorder.clone(),
    }));
    parts
}

fn database_parts(recorder: &Recorder) -> CliParts {
    database_with(recorder, MigrationOutcome::Ok, true)
}

fn database_with(recorder: &Recorder, outcome: MigrationOutcome, build_succeeds: bool) -> CliParts {
    let mut parts = skipping_parts(recorder);
    parts.database = Some(Arc::new(RecordingDatabaseFactory {
        database: Arc::new(FakeDatabase {
            build_succeeds,
            outcome,
            recorder: recorder.clone(),
        }),
        recorder: recorder.clone(),
    }));
    parts
}

#[test]
fn xai_oauth_login_prints_the_saved_file() {
    let recorder = Recorder::default();
    let mut parts = database_parts(&recorder);
    parts.xai_login = Some(Arc::new(RecordingXaiLogin {
        auth_file: PathBuf::from("/home/user/ai/auth.json"),
        expires_at: Some(1_700_000_000),
        recorder: recorder.clone(),
    }));
    let outcome = run(
        &["xai-oauth", "login"],
        &[("DATABASE_URL", DATABASE_URL)],
        &parts,
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(
        outcome
            .output
            .contains("xAI OAuth login successful. Credentials saved to /home/user/ai/auth.json.")
    );
    assert!(
        outcome
            .output
            .contains("Access token expires at 1700000000.")
    );
    assert_eq!(recorder.entries(), ["xai login"]);
}

#[test]
fn xai_oauth_login_needs_its_part() {
    let recorder = Recorder::default();
    let outcome = run(
        &["xai-oauth", "login"],
        &[("DATABASE_URL", DATABASE_URL)],
        &database_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(outcome.stderr.contains("the xAI OAuth login"));
    assert!(recorder.entries().is_empty());
}

#[test]
fn unknown_command_exits_two_before_any_work() {
    let recorder = Recorder::default();
    let outcome = run(
        &["not-a-command"],
        &[("DATABASE_URL", DATABASE_URL)],
        &database_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(2));
    assert!(outcome.stderr.contains("Unknown command: not-a-command"));
    assert!(recorder.entries().is_empty());
}

#[test]
fn version_prints_and_stops_before_the_database_block() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--version"],
        &[("DATABASE_URL", DATABASE_URL)],
        &database_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(outcome.output.contains("LiteLLM: Current Version = "));
    assert!(outcome.output.contains(env!("CARGO_PKG_VERSION")));
    assert!(recorder.entries().is_empty());
}

#[test]
fn validate_config_without_a_path_is_a_usage_error() {
    let recorder = Recorder::default();
    let outcome = run(&["--validate_config"], &[], &database_parts(&recorder));
    assert_eq!(outcome.code, ExitCode::from(2));
    assert!(
        outcome
            .stderr
            .contains("--validate_config requires --config <path>")
    );
    assert!(recorder.entries().is_empty());
}

#[test]
fn validate_config_loads_the_named_file() {
    let recorder = Recorder::default();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.yaml");
    fs::write(&path, CONFIG_FILE).unwrap();
    let text = path.to_str().unwrap();
    let outcome = run(
        &["--validate_config", "--config", text],
        &[],
        &database_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(outcome.output.contains("LiteLLM: config OK (0 models)"));
}

#[test]
fn setup_runs_before_database_startup() {
    let recorder = Recorder::default();
    let outcome = run(&["--setup"], &[], &database_parts(&recorder));
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(outcome.output.contains("Lets get started."));
    assert!(outcome.output.contains("Setup cancelled."));
    assert!(recorder.entries().is_empty());
}

#[test]
fn health_probe_uses_the_injected_transport() {
    let recorder = Recorder::default();
    let mut parts = skipping_parts(&recorder);
    parts.health = Some(Arc::new(RecordingHealth {
        body: "{\"status\":\"healthy\"}".to_owned(),
        recorder: recorder.clone(),
    }));
    let outcome = run(&["--health"], &[], &parts);
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(
        outcome
            .output
            .contains("LiteLLM: Health Testing models in config")
    );
    assert!(outcome.output.contains("    \"status\": \"healthy\""));
    assert_eq!(recorder.entries(), ["GET http://0.0.0.0:4000/health"]);
}

#[test]
fn probe_reports_the_invalid_test_value() {
    let recorder = Recorder::default();
    let outcome = run(&["--test", "--model", "m"], &[], &skipping_parts(&recorder));
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(outcome.output.contains("Model=m"));
    assert!(outcome.stderr.contains("Invalid test value"));
    assert!(recorder.entries().is_empty());
}

#[test]
fn ollama_serve_runs_before_the_database_block() {
    let recorder = Recorder::default();
    let mut parts = database_parts(&recorder);
    parts.processes = Some(Arc::new(RecordingProcesses {
        recorder: recorder.clone(),
    }));
    let outcome = run(
        &["--model", "ollama/llama", "--skip_server_startup"],
        &[],
        &parts,
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(outcome.output.contains(SKIP_MESSAGE));
    let entries = recorder.entries();
    let spawned = positions(&entries, "spawn ollama serve").unwrap();
    let probed = positions(&entries, "probe ").unwrap();
    assert!(spawned < probed);
}

#[test]
fn enforce_prisma_migration_check_only_prints_the_notice() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--enforce_prisma_migration_check", "--skip_server_startup"],
        &[],
        &skipping_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(
        outcome
            .output
            .contains("--enforce_prisma_migration_check is deprecated")
    );
    assert!(outcome.output.contains(SKIP_MESSAGE));
}

#[test]
fn worker_config_carries_the_model_arguments() {
    let recorder = Recorder::default();
    let mut args = value_argv(&MODEL_ARGS);
    args.push("--skip_server_startup");
    let outcome = run(&args, &[("DEBUG", "true")], &skipping_parts(&recorder));
    assert_eq!(outcome.code, ExitCode::from(0));
    let raw = &outcome.environment["WORKER_CONFIG"];
    assert!(!raw.contains("telemetry"));
    let view: WorkerConfigView = serde_json::from_str(raw).unwrap();
    assert_eq!(view.model.as_deref(), Some("m"));
    assert_eq!(view.alias.as_deref(), Some("a"));
    assert_eq!(view.api_base.as_deref(), Some("b"));
    assert_eq!(view.api_version, "v");
    assert!(view.debug.0);
    assert!(!view.detailed_debug.0);
    assert_eq!(view.temperature, Some(0.5_f64));
    assert_eq!(view.max_tokens, Some(7));
    assert_eq!(view.request_timeout, Some(30));
    assert_eq!(
        view.max_budget.as_ref().and_then(Number::as_f64),
        Some(2.5_f64)
    );
    assert!(view.config.is_none());
}

#[test]
fn worker_config_carries_the_boolean_flags_and_headers() {
    let recorder = Recorder::default();
    let outcome = run(
        &[
            "--drop_params",
            "--add_function_to_prompt",
            "--save",
            "--headers",
            "{\"x\":\"y\"}",
            "--skip_server_startup",
        ],
        &[],
        &skipping_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    let raw = &outcome.environment["WORKER_CONFIG"];
    assert!(!raw.contains("telemetry"));
    let view: WorkerConfigView = serde_json::from_str(raw).unwrap();
    assert!(view.drop_params.0);
    assert!(view.add_function_to_prompt.0);
    assert!(view.save.0);
    assert!(!view.use_queue.0);
    assert_eq!(
        view.headers,
        Some(BTreeMap::from([("x".to_owned(), "y".to_owned())]))
    );
}

#[test]
fn environment_flags_fill_the_worker_config() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--skip_server_startup"],
        &[("DEBUG", "true"), ("DETAILED_DEBUG", "true")],
        &skipping_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    let raw = &outcome.environment["WORKER_CONFIG"];
    let view: WorkerConfigView = serde_json::from_str(raw).unwrap();
    assert!(view.debug.0);
    assert!(view.detailed_debug.0);
    assert_eq!(view.api_version, "2025-02-01-preview");
    assert_eq!(
        outcome.environment.get("NUM_WORKERS").map(String::as_str),
        Some("1")
    );
}

#[test]
fn ignored_flags_are_accepted_with_a_warning() {
    let recorder = Recorder::default();
    let outcome = run(
        &[
            "--log_config",
            "logging.ini",
            "--use_queue",
            "--test_async",
            "--num_requests",
            "3",
            "--skip_server_startup",
        ],
        &[],
        &skipping_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(
        outcome
            .stderr
            .contains("warning: --log_config is accepted but has no effect")
    );
    assert!(
        outcome
            .stderr
            .contains("warning: --use_queue is accepted but has no effect")
    );
    assert!(
        outcome
            .stderr
            .contains("warning: --test_async is accepted but has no effect")
    );
    assert!(
        outcome
            .stderr
            .contains("warning: --num_requests is accepted but has no effect")
    );
}

#[test]
fn invalid_headers_value_exits_one() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--headers", "not json", "--skip_server_startup"],
        &[],
        &skipping_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .stderr
            .contains("the --headers value is not valid JSON")
    );
}

#[test]
fn unsupported_database_scheme_exits_one() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--skip_server_startup"],
        &[("DATABASE_URL", "mysql://user:secret@localhost/db")],
        &database_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .stderr
            .contains("DATABASE_URL uses unsupported scheme 'mysql'")
    );
    assert!(recorder.entries().is_empty());
}

#[test]
fn migrations_run_before_the_skip_message() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--skip_server_startup"],
        &[("DATABASE_URL", DATABASE_URL)],
        &database_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(outcome.output.contains(SKIP_MESSAGE));
    let entries = recorder.entries();
    assert!(positions(&entries, "build ").unwrap() < positions(&entries, "migrate").unwrap());
    assert!(
        positions(&entries, "migrate").unwrap() < positions(&entries, "build_indexes").unwrap()
    );
}

#[test]
fn skip_still_checks_the_metrics_port() {
    let recorder = Recorder::default();
    let outcome = run(
        &[
            "--skip_server_startup",
            "--port",
            "4123",
            "--prometheus_metrics_port",
            "4123",
        ],
        &[],
        &skipping_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(2));
    assert!(
        outcome
            .stderr
            .contains("--prometheus_metrics_port must differ from --port")
    );
    assert!(!outcome.output.contains(SKIP_MESSAGE));
}

#[test]
fn database_work_runs_before_the_port_probe() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--skip_server_startup"],
        &[("DATABASE_URL", DATABASE_URL)],
        &database_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    let entries = recorder.entries();
    let migrated = positions(&entries, "build_indexes").unwrap();
    let probed = positions(&entries, "probe ").unwrap();
    assert!(migrated < probed);
}

#[test]
fn unrecoverable_migration_exits_two() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--skip_server_startup"],
        &[("DATABASE_URL", DATABASE_URL)],
        &database_with(&recorder, MigrationOutcome::Unrecoverable, true),
    );
    assert_eq!(outcome.code, ExitCode::from(2));
    assert!(
        outcome
            .stderr
            .contains("Database migration cannot proceed.")
    );
    assert!(!outcome.output.contains(SKIP_MESSAGE));
}

#[test]
fn exhausted_migration_retries_exit_one_after_the_red_line() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--skip_server_startup"],
        &[("DATABASE_URL", DATABASE_URL)],
        &database_with(&recorder, MigrationOutcome::Exhausted, true),
    );
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .output
            .contains("Database setup failed after multiple retries")
    );
    assert!(!outcome.output.contains(SKIP_MESSAGE));
}

#[test]
fn a_failed_index_build_exits_one_after_the_red_line() {
    let recorder = Recorder::default();
    let outcome = run(
        &["--skip_server_startup"],
        &[("DATABASE_URL", DATABASE_URL)],
        &database_with(&recorder, MigrationOutcome::Ok, false),
    );
    assert_eq!(outcome.code, ExitCode::from(1));
    assert!(
        outcome
            .output
            .contains("Database setup failed after multiple retries")
    );
    assert!(!outcome.output.contains(SKIP_MESSAGE));
}

#[test]
fn disabled_schema_updates_only_check_the_schema() {
    let recorder = Recorder::default();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("config.yaml");
    fs::write(
        &path,
        "general_settings:\n  disable_prisma_schema_update: true\n",
    )
    .unwrap();
    let text = path.to_str().unwrap();
    let outcome = run(
        &["--config", text, "--skip_server_startup"],
        &[("DATABASE_URL", DATABASE_URL)],
        &database_parts(&recorder),
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(outcome.output.contains(SKIP_MESSAGE));
    let entries = recorder.entries();
    assert!(
        entries
            .iter()
            .any(|entry| entry.starts_with("build updates=false"))
    );
    assert!(positions(&entries, "check").is_some());
    assert!(positions(&entries, "migrate").is_none());
}

#[test]
fn iam_token_auth_applies_before_migrations() {
    let recorder = Recorder::default();
    let mut parts = database_parts(&recorder);
    parts.tokens = Some(Arc::new(RecordingTokens {
        writer_url: DATABASE_URL.to_owned(),
        recorder: recorder.clone(),
    }));
    let outcome = run(
        &["--iam_token_db_auth", "--skip_server_startup"],
        &[],
        &parts,
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(outcome.output.contains(SKIP_MESSAGE));
    let entries = recorder.entries();
    assert!(
        positions(&entries, "tokens iam=true azure=false").unwrap()
            < positions(&entries, "migrate").unwrap()
    );
    assert_eq!(
        outcome
            .environment
            .get(IAM_TOKEN_DB_AUTH_ENV_VAR)
            .map(String::as_str),
        Some("True")
    );
}

#[test]
fn use_aws_kms_decrypts_the_environment() {
    let recorder = Recorder::default();
    let mut parts = database_parts(&recorder);
    parts.kms = Some(Arc::new(RecordingKms {
        decrypted: BTreeMap::from([("DATABASE_URL".to_owned(), DATABASE_URL.to_owned())]),
        recorder: recorder.clone(),
    }));
    let outcome = run(
        &["--skip_server_startup"],
        &[("USE_AWS_KMS", "True")],
        &parts,
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(outcome.output.contains(SKIP_MESSAGE));
    let entries = recorder.entries();
    let decrypted = positions(&entries, "kms ").unwrap();
    let migrated = positions(&entries, "migrate").unwrap();
    assert!(decrypted < migrated);
}

#[test]
fn use_aws_kms_other_spellings_do_not_decrypt() {
    let recorder = Recorder::default();
    let mut parts = database_parts(&recorder);
    parts.kms = Some(Arc::new(RecordingKms {
        decrypted: BTreeMap::new(),
        recorder: recorder.clone(),
    }));
    let outcome = run(
        &["--skip_server_startup"],
        &[("USE_AWS_KMS", "true")],
        &parts,
    );
    assert_eq!(outcome.code, ExitCode::from(0));
    assert!(outcome.output.contains(SKIP_MESSAGE));
    assert!(positions(&recorder.entries(), "kms ").is_none());
}
