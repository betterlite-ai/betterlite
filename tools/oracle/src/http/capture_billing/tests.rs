#![cfg(test)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

use betterlite_oracle_runner::case::BodyKind;
use betterlite_oracle_runner::helpers::{generate_prisma_client, sync_litellm};
use betterlite_postgres_fixture::connection::{PostgresFixture, RandomDatabaseName};
use secrecy::{ExposeSecret as _, SecretString};
use serde_json::Value;

use super::{
    ADMIN_KEY, ADMIN_KEY_VARIABLE, FIXTURE_DIRECTORY, MODE_VARIABLE, PYTHON_PATH_VARIABLE,
    STARTUP_HOOK, STARTUP_HOOKS_VARIABLE,
};
use crate::OracleError;
use crate::case::{Request, decode_case};
use crate::cli::Options;
use crate::gateway::{self, GatewayInput};
use crate::http::{Response, client, send};
use crate::process::Gateway;
use crate::runner::DatabaseEnvironment;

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

#[test]
fn every_mode_injects_the_fixed_fixture_environment() {
    for mode in ["success", "zero_bill", "provider_failure"] {
        let source = fixture_case(mode);
        let decoded = decode_case(Path::new("<bytes>"), source.as_bytes()).expect("case decodes");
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

#[test]
fn controlled_environment_values_are_rejected() {
    for variable in [
        STARTUP_HOOKS_VARIABLE,
        PYTHON_PATH_VARIABLE,
        MODE_VARIABLE,
        ADMIN_KEY_VARIABLE,
    ] {
        let source =
            fixture_case("success").replace("env: {}", &format!("env: {{{variable}: value}}"));
        let result = decode_case(Path::new("<bytes>"), source.as_bytes());
        assert!(
            matches!(result, Err(OracleError::CaseInvalid { .. })),
            "{variable} should be rejected"
        );
    }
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

#[test]
fn replays_the_http_case_corpus() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/corpus/http_case");
    let mut entries = fs::read_dir(root)
        .expect("the http case corpus folder reads")
        .map(|entry| entry.expect("a corpus entry").path())
        .collect::<Vec<_>>();
    entries.sort();
    let mut replayed = 0_usize;
    for path in &entries {
        let name = path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or_default();
        if name == "capture-billing-valid" {
            replayed = replayed.saturating_add(replay_valid_folder(path));
            continue;
        }
        if !name.starts_with("capture-billing-") {
            continue;
        }
        let bytes = fs::read(path).expect("a rejected capture billing seed reads");
        let result = decode_case(path, &bytes);
        assert!(
            matches!(result, Err(OracleError::CaseInvalid { .. })),
            "{name} should be rejected"
        );
        replayed = replayed.saturating_add(1);
    }
    assert!(
        replayed >= 9,
        "the capture billing corpus carries its valid and rejected seeds"
    );
}

fn replay_valid_folder(directory: &Path) -> usize {
    let mut seeds = fs::read_dir(directory)
        .expect("the valid capture billing folder reads")
        .map(|entry| entry.expect("a seed entry").path())
        .collect::<Vec<_>>();
    seeds.sort();
    for seed in &seeds {
        let bytes = fs::read(seed).expect("a valid capture billing seed reads");
        let decoded = decode_case(seed, &bytes).expect("a valid capture billing seed decodes");
        assert_eq!(
            decoded.env.get(MODE_VARIABLE).map(String::as_str),
            Some(
                seed.file_stem()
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
    seeds.len()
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
    let url = serde_json::to_string(configured.expose_secret())
        .expect("the database URL serializes as a YAML string");
    let config =
        format!("general_settings:\n  database_url: {url}\n  disable_prisma_schema_update: true\n");
    fs::write(&config_path, config).expect("the gateway config writes");
    let options = Options {
        self_check: true,
        paths: Vec::new(),
    };
    let input = GatewayInput {
        options: &options,
        group_dir: &directory,
        config_path: &config_path,
        case_env: &case.env,
    };
    let gateway = gateway::start(&input, true).expect("the litellm proxy starts");
    Booted {
        gateway,
        database: Some(database),
    }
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
    assert!((rate - 13.0_f64 / 15.0_f64).abs() < 1e-9_f64);
    assert_eq!(response.body["below_threshold"], true);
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
    assert_eq!(response.body["below_threshold"], false);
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
