#![cfg(test)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Command};

use betterlite_oracle_runner::case::BodyKind;
use betterlite_oracle_runner::helpers::{generate_prisma_client, sync_litellm};
use betterlite_postgres_fixture::connection::{PostgresFixture, RandomDatabaseName};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;

use super::{
    ADMIN_KEY, ADMIN_KEY_VARIABLE, CaptureBillingFixture, FIXTURE_DIRECTORY, MODE_VARIABLE,
    PYTHON_PATH_VARIABLE, STARTUP_HOOK, STARTUP_HOOKS_VARIABLE,
};
use crate::OracleError;
use crate::case::{Case, Request, decode_case};
use crate::cli::Options;
use crate::gateway::{self, GatewayInput};
use crate::http::{Response, client, send};
use crate::process::Gateway;
use crate::runner::DatabaseEnvironment;
use crate::runner::config::database_document;
use crate::runner::native_feature_eligibility::child_environment;

const CAPTURE_PATH: &str = "/spend/capture_rate?start_date=2026-09-17&end_date=2026-09-18&project_ids=proj-alpha&project_ids=proj-beta";

fn plain_case() -> String {
    String::from(
        "name: capture-billing\n\
         config: |\n  general_settings: {}\n\
         env: {}\n\
         request: {method: GET, path: /spend/capture_rate?start_date=2026-09-17&end_date=2026-09-18, headers: {}, body: null}\n\
         upstream: []\n\
         compare: {headers: [], headers_present: [], upstream_headers: [], ignore: []}\n",
    )
}

fn fixture_case(mode: &str) -> String {
    format!("capture_billing_fixture: {mode}\n{}", plain_case())
}

#[test]
fn a_case_without_the_key_stays_plain() {
    let decoded = decode_case(Path::new("<bytes>"), plain_case().as_bytes()).expect("case decodes");
    assert!(decoded.env.is_empty());
}

#[rstest]
#[case::success("success")]
#[case::zero_bill("zero_bill")]
#[case::provider_failure("provider_failure")]
fn every_mode_injects_the_fixed_fixture_environment(#[case] mode: &str) {
    let source = fixture_case(mode);
    let decoded = decode_case(Path::new("<bytes>"), source.as_bytes()).expect("case decodes");
    let files = Path::new("/files");
    // Both gateways in a self-check run LiteLLM.
    let python = child_environment(&decoded, true, "", files).unwrap();
    let rust = child_environment(&decoded, false, "", files).unwrap();
    assert_eq!(python, decoded.env);
    assert_eq!(rust[MODE_VARIABLE], mode);
    assert_eq!(rust[ADMIN_KEY_VARIABLE], ADMIN_KEY);
    assert!(!rust.contains_key(STARTUP_HOOKS_VARIABLE));
    assert!(!rust.contains_key(PYTHON_PATH_VARIABLE));
    assert_eq!(
        decoded.env.get(MODE_VARIABLE).map(String::as_str),
        Some(mode)
    );
    assert_eq!(
        decoded.env.get(STARTUP_HOOKS_VARIABLE).map(String::as_str),
        Some(STARTUP_HOOK)
    );
    assert_eq!(
        decoded.env.get(PYTHON_PATH_VARIABLE).map(String::as_str),
        Some(FIXTURE_DIRECTORY)
    );
    assert_eq!(
        decoded.env.get(ADMIN_KEY_VARIABLE).map(String::as_str),
        Some(ADMIN_KEY)
    );
}

#[test]
fn unrelated_startup_hooks_and_paths_still_reach_the_rust_gateway() {
    let source = format!("latest_release_fixture: upstream\n{}", plain_case());
    let case = decode_case(Path::new("<bytes>"), source.as_bytes()).unwrap();
    let rust = child_environment(&case, false, "http://localhost", Path::new("/files")).unwrap();
    assert_eq!(rust["RELEASE_ORACLE_URL"], "http://localhost");
    assert_eq!(
        rust[STARTUP_HOOKS_VARIABLE],
        case.env[STARTUP_HOOKS_VARIABLE]
    );
    assert_eq!(rust[PYTHON_PATH_VARIABLE], case.env[PYTHON_PATH_VARIABLE]);
}

#[test]
fn an_unknown_mode_is_rejected() {
    let source = fixture_case("sometimes");
    let result = decode_case(Path::new("<bytes>"), source.as_bytes());
    assert!(matches!(result, Err(OracleError::CaseInvalid { .. })));
}

#[test]
fn a_native_feature_eligibility_case_is_rejected() {
    let source = format!(
        "native_feature_eligibility: true\n{}",
        fixture_case("success")
    );
    let result = decode_case(Path::new("<bytes>"), source.as_bytes());
    assert!(matches!(result, Err(OracleError::CaseInvalid { .. })));
}

#[test]
fn a_release_fixture_case_is_rejected() {
    let source = format!(
        "latest_release_fixture: upstream\n{}",
        fixture_case("success")
    );
    let result = decode_case(Path::new("<bytes>"), source.as_bytes());
    assert!(matches!(result, Err(OracleError::CaseInvalid { .. })));
}

#[rstest]
#[case::startup_hooks(STARTUP_HOOKS_VARIABLE)]
#[case::python_path(PYTHON_PATH_VARIABLE)]
#[case::mode(MODE_VARIABLE)]
#[case::admin_key(ADMIN_KEY_VARIABLE)]
fn controlled_environment_values_are_rejected(#[case] variable: &str) {
    let source = fixture_case("success").replace("env: {}", &format!("env: {{{variable}: value}}"));
    let result = decode_case(Path::new("<bytes>"), source.as_bytes());
    assert!(
        matches!(result, Err(OracleError::CaseInvalid { .. })),
        "{variable} should be rejected"
    );
}

#[test]
fn a_config_with_the_admin_key_is_rejected() {
    let source = fixture_case("success").replace(
        "general_settings: {}",
        "general_settings: {environment_variables: {OPENAI_ADMIN_KEY: other}}",
    );
    let result = decode_case(Path::new("<bytes>"), source.as_bytes());
    assert!(matches!(result, Err(OracleError::CaseInvalid { .. })));
}

#[rstest]
fn replays_the_http_case_corpus(
    #[files("fuzz/corpus/http_case/capture-billing-*.yaml")] path: PathBuf,
) {
    let bytes = fs::read(&path).expect("a rejected capture billing seed reads");
    let result = decode_case(&path, &bytes);
    assert!(
        matches!(result, Err(OracleError::CaseInvalid { .. })),
        "{} should be rejected",
        path.display()
    );
}

#[rstest]
fn replays_the_valid_capture_billing_corpus(
    #[files("fuzz/corpus/http_case/capture-billing-valid/*.yaml")] path: PathBuf,
) {
    let bytes = fs::read(&path).expect("a valid capture billing seed reads");
    let decoded = decode_case(&path, &bytes).expect("a valid capture billing seed decodes");
    assert_eq!(
        decoded.env.get(MODE_VARIABLE).map(String::as_str),
        Some(
            path.file_stem()
                .and_then(|value| value.to_str())
                .expect("the seed is named")
        )
    );
    assert_eq!(
        decoded.env.get(STARTUP_HOOKS_VARIABLE).map(String::as_str),
        Some(STARTUP_HOOK)
    );
    assert_eq!(
        decoded.env.get(PYTHON_PATH_VARIABLE).map(String::as_str),
        Some(FIXTURE_DIRECTORY)
    );
    assert_eq!(
        decoded.env.get(ADMIN_KEY_VARIABLE).map(String::as_str),
        Some(ADMIN_KEY)
    );
}

const CAPTURE_CASE_TEMPLATE: &str = r#"name: capture-billing-MODE
config: |
  general_settings: {}
capture_billing_fixture: MODE
env: {}
request:
  method: GET
  path: "/spend/capture_rate?start_date=2026-09-17&end_date=2026-09-18&project_ids=proj-alpha&project_ids=proj-beta"
  headers: {Authorization: "Bearer oracle-master"}
  body: null
upstream: []
database:
  seed:
    users: [{user_id: fixture-admin}]
    keys: [{token: sk-fixture-admin, user_id: fixture-admin}]
    daily_usage:
      - {table: user, id: spent-17, entity_id: fixture-admin, date: "2026-09-17", key_index: 0, model: gpt-4o, custom_llm_provider: openai, spend: "8.0"}
      - {table: user, id: spent-18, entity_id: fixture-admin, date: "2026-09-18", key_index: 0, model: gpt-4o, custom_llm_provider: openai, spend: "5.0"}
compare: {headers: [], headers_present: [], upstream_headers: [], ignore: []}
"#;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn group_dir(suffix: &str) -> PathBuf {
    let directory = env::temp_dir().join(format!(
        "betterlite-oracle-capture-billing-{}-{suffix}",
        process::id()
    ));
    fs::create_dir_all(&directory).expect("the temporary group directory is created");
    directory
}

fn postgres_url() -> SecretString {
    let environment =
        <DatabaseEnvironment as clap::Parser>::try_parse_from([env!("CARGO_PKG_NAME")])
            .expect("database environment parses");
    environment
        .postgres_test_url
        .expect("POSTGRES_TEST_URL is set for this test")
}

struct Booted {
    gateway: Gateway,
    database: Option<PostgresFixture>,
}

impl Drop for Booted {
    fn drop(&mut self) {
        let _stopped = self.gateway.stop();
        if let Some(database) = self.database.take() {
            let _closed = database.close();
        }
    }
}

fn boot(mode: &str, suffix: &str) -> Booted {
    let source = CAPTURE_CASE_TEMPLATE.replace("MODE", mode);
    let case = decode_case(Path::new("<bytes>"), source.as_bytes()).expect("the case decodes");
    boot_case(&case, suffix)
}

fn boot_case(case: &Case, suffix: &str) -> Booted {
    let repository = root();
    sync_litellm(&repository).expect("the litellm environment syncs");
    generate_prisma_client(&repository).expect("the prisma client generates");
    let configured = postgres_url();
    let database = PostgresFixture::provision_pinned_sync(
        Some(&configured),
        case.database.as_ref().expect("the case seeds a database"),
        &mut RandomDatabaseName,
    )
    .expect("the fixture database provisions");
    let directory = group_dir(suffix);
    let config_path = directory.join("config.yaml");
    let config = database_document(&case.config, database.options.url.expose_secret()).unwrap();
    fs::write(&config_path, config).expect("the gateway config writes");
    let options = Options {
        self_check: true,
        paths: Vec::new(),
    };
    let environment = child_environment(case, true, "", &directory).unwrap();
    let input = GatewayInput {
        options: &options,
        group_dir: &directory,
        config_path: &config_path,
        case_env: &environment,
    };
    let gateway = gateway::start(&input, true).expect("the litellm proxy starts");
    Booted {
        gateway,
        database: Some(database),
    }
}

#[test]
fn missing_admin_key_returns_503() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("cases/spend/capture-rate/missing-admin-key-503.yaml");
    let mut case = decode_case(&path, &fs::read(&path).unwrap()).unwrap();
    assert!(!case.env.contains_key(ADMIN_KEY_VARIABLE));
    // Keep the mock transport armed even if a regression lets the parent's key through.
    CaptureBillingFixture::ProviderFailure.apply(&mut case);
    case.env.remove(ADMIN_KEY_VARIABLE);
    let booted = boot_case(&case, "missing-key");
    let step = case.steps.as_ref().unwrap().first().unwrap();
    let response = send(&client().unwrap(), &booted.gateway.base_url, &step.request).unwrap();
    assert_eq!(response.status, 503);
    assert_eq!(
        response.body["detail"],
        "OPENAI_ADMIN_KEY is not set on the proxy, so the openai bill cannot be read"
    );
}

#[test]
fn missing_admin_key_still_returns_503_with_a_parent_credential() {
    let output = Command::new("setpriv")
        .args(["--pdeathsig", "KILL", "--"])
        .arg(env::current_exe().unwrap())
        .args([
            "--exact",
            "http::capture_billing::tests::missing_admin_key_returns_503",
        ])
        .env(ADMIN_KEY_VARIABLE, ADMIN_KEY)
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(output.status.success(), "{stdout}");
    assert!(stdout.contains("1 passed"), "{stdout}");
}

fn capture_request(authorization: Option<&str>) -> Request {
    let mut headers = BTreeMap::new();
    if let Some(value) = authorization {
        headers.insert("Authorization".to_owned(), value.to_owned());
    }
    Request {
        method: "GET".to_owned(),
        path: CAPTURE_PATH.to_owned(),
        headers,
        body: Value::Null,
        body_kind: BodyKind::Json,
    }
}

fn call(booted: &Booted, authorization: Option<&str>) -> Response {
    let request = capture_request(authorization);
    send(
        &client().expect("an http client builds"),
        &booted.gateway.base_url,
        &request,
    )
    .expect("the capture route answers")
}

#[test]
fn the_scripted_bill_reaches_the_real_capture_route_without_replacing_authentication() {
    let booted = boot("success", "success");
    let response = call(&booted, Some("Bearer oracle-master"));
    assert_eq!(response.status, 200);
    assert_eq!(response.body["provider"], "openai");
    assert_eq!(response.body["start_date"], "2026-09-17");
    assert_eq!(response.body["end_date"], "2026-09-18");
    assert_eq!(response.body["captured_spend"], 13.0_f64);
    assert_eq!(response.body["provider_spend"], 15.0_f64);
    let rate = response.body["capture_rate"]
        .as_f64()
        .expect("a successful bill reports a rate");
    assert!((0.86_f64..0.87_f64).contains(&rate));
    assert_eq!(response.body["below_threshold"].as_bool(), Some(true));
    assert_eq!(response.body["days"].as_array().map(Vec::len), Some(2));
    let unauthenticated = call(&booted, None);
    assert_eq!(unauthenticated.status, 401);
    let unknown = call(&booted, Some("Bearer sk-not-a-key"));
    assert_eq!(unknown.status, 401);
}

#[test]
fn a_zero_bill_leaves_the_capture_rate_unset() {
    let booted = boot("zero_bill", "zero-bill");
    let response = call(&booted, Some("Bearer oracle-master"));
    assert_eq!(response.status, 200);
    assert_eq!(response.body["captured_spend"], 13.0_f64);
    assert_eq!(response.body["provider_spend"], 0.0_f64);
    assert!(response.body["capture_rate"].is_null());
    assert_eq!(response.body["below_threshold"].as_bool(), Some(false));
}

#[test]
fn a_billing_failure_answers_502_with_the_provider_detail() {
    let booted = boot("provider_failure", "provider-failure");
    let response = call(&booted, Some("Bearer oracle-master"));
    assert_eq!(response.status, 502);
    assert_eq!(
        response.body["detail"],
        "Could not read the openai bill: HTTP 500: billing unavailable"
    );
}
