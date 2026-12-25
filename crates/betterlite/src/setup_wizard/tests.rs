#![cfg(test)]

use std::collections::{BTreeMap, VecDeque};
use std::env::current_exe;
use std::fs::read_to_string;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;

use indexmap::IndexMap;
use rstest::rstest;
use secrecy::SecretString;
use tempfile::tempdir;

use super::config::build_config;
use super::{
    KeyCheck, Launcher, MasterKeySource, WizardDeps, WizardIo, WizardOutcome, run_setup_wizard,
};
use crate::provider_selection::PROVIDERS;

struct Checks(Mutex<VecDeque<bool>>, Mutex<Vec<(String, String)>>);
impl KeyCheck for Checks {
    fn check(&self, model: &str, api_key: &str) -> bool {
        self.1
            .lock()
            .unwrap()
            .push((model.to_owned(), api_key.to_owned()));
        self.0.lock().unwrap().pop_front().unwrap()
    }
}
struct Entropy;
impl MasterKeySource for Entropy {
    fn bytes(&self) -> io::Result<[u8; 32]> {
        Ok([255; 32])
    }
}
#[derive(Default)]
struct Launches(Mutex<Vec<(PathBuf, Vec<String>)>>);
impl Launcher for Launches {
    fn exec(&self, program: &Path, args: &[String]) -> io::Error {
        self.0
            .lock()
            .unwrap()
            .push((program.to_owned(), args.to_vec()));
        io::Error::other("launch refused")
    }
}
fn drive(
    input: &str,
    directory: &Path,
    checks: &Checks,
    launch: &Launches,
) -> (WizardOutcome, String) {
    let mut reader = Cursor::new(input);
    let mut output = Vec::new();
    let mut io = WizardIo {
        reader: &mut reader,
        writer: &mut output,
        is_tty: false,
        colors: false,
    };
    let environment = BTreeMap::<String, String>::new();
    let deps = WizardDeps {
        version: "test-version",
        directory,
        checks,
        random: &Entropy,
        launcher: launch,
        environment: &environment,
    };
    let outcome = run_setup_wizard(&mut io, &deps);
    (outcome, String::from_utf8(output).unwrap())
}
#[rstest]
#[case::selection("")]
#[case::key("1\n")]
#[case::skip("1\n\n")]
#[case::retry("1\nbad\n")]
#[case::replacement("1\nbad\ny\n")]
#[case::extra("5\nkey\n")]
#[case::extra_region("5\nkey\nsecret\n")]
#[case::azure_base("4\nkey\n")]
#[case::azure_deployment("4\nkey\nbase\n")]
#[case::port("6\n")]
#[case::master("6\n\n")]
#[case::start("6\n\nmaster\n")]
fn eof_cancels_every_step(#[case] input: &str) {
    let directory = tempdir().unwrap();
    let checks = Checks(Mutex::new(VecDeque::from([false])), Mutex::default());
    let (outcome, output) = drive(input, directory.path(), &checks, &Launches::default());
    assert_eq!(outcome, WizardOutcome::Cancelled);
    assert!(output.ends_with("\n\n  Setup cancelled.\n\n"));
}
#[test]
fn skip_retry_saves_replacement() {
    let directory = tempdir().unwrap();
    let checks = Checks(Mutex::new(VecDeque::from([false, true])), Mutex::default());
    let (outcome, output) = drive(
        "1,2,6\n\nN\nbad\nY\ngood\n\nY\n\nmaster\nno\n",
        directory.path(),
        &checks,
        &Launches::default(),
    );
    assert_eq!(outcome, WizardOutcome::Saved);
    let config = read_to_string(directory.path().join("litellm_config.yaml")).unwrap();
    assert!(config.contains("OPENAI_API_KEY: \"good\""));
    assert!(!config.contains("ANTHROPIC_API_KEY"));
    assert!(output.contains("OpenAI connected successfully"));
    assert!(output.contains("\u{2718} OpenAI \u{2014} invalid API key"));
    assert!(output.contains("Ollama: no key needed (uses local Ollama)"));
    assert!(output.contains("http://localhost:4000/health"));
    assert_eq!(
        *checks.1.lock().unwrap(),
        [
            ("gpt-4o-mini".to_owned(), "bad".to_owned()),
            ("gpt-4o-mini".to_owned(), "good".to_owned())
        ]
    );
}
#[rstest]
#[case::decline("n\n")]
#[case::empty_replacement("y\n\n")]
fn invalid_key_is_kept(#[case] retry: &str) {
    let directory = tempdir().unwrap();
    let checks = Checks(Mutex::new(VecDeque::from([false])), Mutex::default());
    let input = format!("1\nbad\n{retry}\nmaster\nn\n");
    let (outcome, _) = drive(&input, directory.path(), &checks, &Launches::default());
    assert_eq!(outcome, WizardOutcome::Saved);
    assert!(
        read_to_string(directory.path().join("litellm_config.yaml"))
            .unwrap()
            .contains("OPENAI_API_KEY: \"bad\"")
    );
}
#[rstest]
#[case::minimum("1", 1)]
#[case::maximum("65535", u16::MAX)]
#[case::default("", 4000)]
fn ports_and_generated_key(#[case] port: &str, #[case] expected: u16) {
    let directory = tempdir().unwrap();
    let checks = Checks(Mutex::default(), Mutex::default());
    let input = format!("6\n0\n65536\n-1\n+1\nabc\n{port}\n\nn\n");
    let (outcome, output) = drive(&input, directory.path(), &checks, &Launches::default());
    assert_eq!(outcome, WizardOutcome::Saved);
    assert_eq!(
        output
            .matches("Enter a valid port number (1\u{2013}65535).")
            .count(),
        5
    );
    let config = read_to_string(directory.path().join("litellm_config.yaml")).unwrap();
    assert!(config.contains(&format!("master_key: \"sk-{}8\"", "_".repeat(42))));
    assert!(output.contains(&format!("--port {expected}")));
}
#[rstest]
#[case::empty("")]
#[case::yes("YeS")]
#[case::short("Y")]
fn start_reports_exec_failure(#[case] answer: &str) {
    let directory = tempdir().unwrap();
    let launch = Launches::default();
    let checks = Checks(Mutex::default(), Mutex::default());
    let (outcome, output) = drive(
        &format!("6\n4500\nmaster\n{answer}\n"),
        directory.path(),
        &checks,
        &launch,
    );
    assert_eq!(outcome, WizardOutcome::LaunchFailed);
    assert_eq!(
        *launch.0.lock().unwrap(),
        [(
            current_exe().unwrap(),
            vec![
                "--config".to_owned(),
                directory
                    .path()
                    .join("litellm_config.yaml")
                    .display()
                    .to_string(),
                "--port".to_owned(),
                "4500".to_owned()
            ]
        )]
    );
    assert!(output.contains("\u{2718} Could not start proxy: launch refused"));
    assert!(output.contains("http://localhost:4500/ui  (login with your master key)"));
}
#[test]
fn write_failure_stops_before_launch() {
    let directory = tempdir().unwrap();
    let launch = Launches::default();
    let checks = Checks(Mutex::default(), Mutex::default());
    let (outcome, output) = drive(
        "6\n\nmaster\n",
        &directory.path().join("absent"),
        &checks,
        &launch,
    );
    assert_eq!(outcome, WizardOutcome::WriteFailed);
    assert!(output.contains("\u{2718} Could not write config:"));
    assert!(output.ends_with("  Try running from a directory you have write access to.\n\n"));
    assert!(launch.0.lock().unwrap().is_empty());
}
#[test]
fn azure_and_bedrock_collect_in_order() {
    let directory = tempdir().unwrap();
    let checks = Checks(Mutex::default(), Mutex::default());
    let (outcome, _) = drive(
        "4,5\nazure-key\nhttps://azure/\nmy-model\naccess\nsecret\nregion\n\nmaster\nn\n",
        directory.path(),
        &checks,
        &Launches::default(),
    );
    assert_eq!(outcome, WizardOutcome::Saved);
    let config = read_to_string(directory.path().join("litellm_config.yaml")).unwrap();
    assert!(config.contains("model_name: azure-my-model"));
    assert!(config.contains("api_base: \"https://azure/\"\n      api_version: 2024-07-01-preview"));
    assert!(config.ends_with("environment_variables:\n  AZURE_AI_API_KEY: \"azure-key\"\n  AWS_SECRET_ACCESS_KEY: \"secret\"\n  AWS_REGION_NAME: \"region\"\n  AWS_ACCESS_KEY_ID: \"access\"\n"));
    assert!(checks.1.lock().unwrap().is_empty());
}
#[test]
fn config_skips_and_escapes() {
    let providers = PROVIDERS.iter().collect::<Vec<_>>();
    let env = IndexMap::from([("_LITELLM_UNUSED".to_owned(), SecretString::from("hidden"))]);
    let config = build_config(&providers, &env, &SecretString::from("a\"b\\c\n"));
    assert_eq!(
        config,
        "model_list:\n  - model_name: llama3.2\n    litellm_params:\n      model: ollama/llama3.2\n      api_base: \"http://localhost:11434\"\n  - model_name: mistral\n    litellm_params:\n      model: ollama/mistral\n      api_base: \"http://localhost:11434\"\n\ngeneral_settings:\n  master_key: \"a\\\"b\\\\c\\n\"\n"
    );
    assert_eq!(env.len(), 1);
}

mod config;
mod output;
mod probe;

#[test]
fn omitted_extra_keys_are_not_saved() {
    let directory = tempdir().unwrap();
    let checks = Checks(Mutex::default(), Mutex::default());
    let (outcome, output) = drive(
        "4,5\nazure-key\n\n\naccess\n\n\n\nmaster\nn\n",
        directory.path(),
        &checks,
        &Launches::default(),
    );
    assert_eq!(outcome, WizardOutcome::Saved);
    let config = read_to_string(directory.path().join("litellm_config.yaml")).unwrap();
    assert!(!config.contains("api_base:"));
    assert!(!config.contains("AWS_SECRET_ACCESS_KEY:"));
    assert!(!config.contains("AWS_REGION_NAME:"));
    assert!(!config.contains("azure/"));
    assert!(output.contains("Azure endpoint URL https://<resource>.openai.azure.com/: "));
    assert!(output.contains("AWS_REGION_NAME us-east-1: "));
}

#[test]
fn io_failure_is_not_cancellation() {
    let mut reader = Cursor::new("6\n");
    let mut writer = Vec::new();
    let mut io = WizardIo {
        reader: &mut reader,
        writer: &mut writer,
        is_tty: false,
        colors: false,
    };
    let checks = Checks(Mutex::default(), Mutex::default());
    let environment = BTreeMap::<String, String>::new();
    let deps = WizardDeps {
        version: "test",
        directory: Path::new("."),
        checks: &checks,
        random: &Entropy,
        launcher: &Launches::default(),
        environment: &environment,
    };
    let mut broken = io::empty();
    io.reader = &mut broken;
    // A failing output is not an EOF from the input reader.
    let mut output = FailingWriter;
    io.writer = &mut output;
    assert_eq!(run_setup_wizard(&mut io, &deps), WizardOutcome::Failed);
}
struct FailingWriter;
impl io::Write for FailingWriter {
    fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("broken output"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::other("broken output"))
    }
}

#[tokio::test]
async fn cli_setup_stops_before_server() {
    use crate::proxy_cli::{
        deps::{CliIo, CliParts},
        run_cli,
    };
    let (io, stdout, stderr) = CliIo::buffered();
    let mut environment = BTreeMap::new();
    let result = run_cli(
        &["--setup".to_owned(), "--version".to_owned()],
        &mut environment,
        &io,
        &CliParts::default(),
    )
    .await;
    assert_eq!(result, ExitCode::SUCCESS);
    assert!(stdout.text().contains("Lets get started."));
    assert!(stdout.text().contains("Setup cancelled."));
    assert!(stderr.text().is_empty());
    assert!(!environment.contains_key("WORKER_CONFIG"));
}

#[test]
fn sections_and_welcome_are_printed() {
    let directory = tempdir().unwrap();
    let checks = Checks(Mutex::default(), Mutex::default());
    let (outcome, output) = drive(
        "6\n\nmaster\nn\n",
        directory.path(),
        &checks,
        &Launches::default(),
    );
    assert_eq!(outcome, WizardOutcome::Saved);
    assert!(output.contains("Welcome to LiteLLM vtest-version"));
    assert!(output.contains("  Lets get started.\n\n"));
    let divider = format!("  {}", "\u{254c}".repeat(74));
    assert!(output.contains(&format!("\n{divider}\n\n  Enter your API keys\n  Keys are stored only in the generated config file.\n  Tip: add litellm_config.yaml to .gitignore to avoid committing secrets.\n\n")));
    assert!(output.contains(&format!(
        "\n{divider}\n\n  Proxy settings\n\n  \u{276f} Port [4000]: "
    )));
}

struct FailedEntropy;
impl MasterKeySource for FailedEntropy {
    fn bytes(&self) -> io::Result<[u8; 32]> {
        Err(io::Error::other("entropy failed"))
    }
}
#[test]
fn entropy_failure_is_reported() {
    let mut reader = Cursor::new("\n\n");
    let mut output = Vec::new();
    let mut io = WizardIo {
        reader: &mut reader,
        writer: &mut output,
        is_tty: false,
        colors: false,
    };
    assert!(
        matches!(super::keys::settings(&mut io, &FailedEntropy), Err(super::WizardError::Io(error)) if error.to_string() == "entropy failed")
    );
}
