#![cfg(test)]

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use rstest::rstest;
use serde::Serialize;
use serde_json::Value;

use super::write;
use crate::OracleError;
use crate::case::{Case, decode_case};
use crate::http::saml_idp::driver::{METADATA_MARKER, SamlSigner};
use crate::runner::group_key;
use crate::runner::native_feature_eligibility::child_environment;
use betterlite_oracle_runner::helpers::sync_litellm;

const UPSTREAM: &str = "http://127.0.0.1:9";
const CHATGPT_AUTH: &str = r#"{"access_token": "chatgpt-token", "refresh_token": "chatgpt-refresh", "expires_at": 4102444800}"#;
const COPILOT_ACCESS_TOKEN: &str = "copilot-access-token";
const COPILOT_API_KEY: &str = r#"{"token": "copilot-api-key", "expires_at": 4102444800, "endpoints": {"api": "{{upstream}}"}}"#;

#[derive(Serialize)]
struct RequestDocument {
    method: &'static str,
    path: &'static str,
    headers: BTreeMap<String, String>,
    body: Value,
}

#[derive(Serialize)]
struct CaseDocument {
    name: &'static str,
    config: &'static str,
    env: BTreeMap<String, String>,
    request: RequestDocument,
    upstream: Vec<Value>,
    config_files: BTreeMap<String, String>,
    files: BTreeMap<String, String>,
}

fn decode(
    files: BTreeMap<String, String>,
    config_files: BTreeMap<String, String>,
    env: BTreeMap<String, String>,
) -> Result<Case, OracleError> {
    let document = CaseDocument {
        name: "files-fixture",
        config: "general_settings:\n  master_key: oracle-master\n",
        env,
        request: RequestDocument {
            method: "POST",
            path: "/v1/chat/completions",
            headers: BTreeMap::new(),
            body: Value::Null,
        },
        upstream: Vec::new(),
        config_files,
        files,
    };
    decode_case(
        Path::new("<files>"),
        &serde_json::to_vec(&document).map_err(OracleError::Json)?,
    )
}

fn decode_token_case() -> Case {
    let files = BTreeMap::from([
        ("chatgpt/auth.json".to_owned(), CHATGPT_AUTH.to_owned()),
        (
            "copilot/access-token".to_owned(),
            COPILOT_ACCESS_TOKEN.to_owned(),
        ),
        (
            "copilot/api-key.json".to_owned(),
            COPILOT_API_KEY.to_owned(),
        ),
    ]);
    let environment = BTreeMap::from([
        (
            "CHATGPT_TOKEN_DIR".to_owned(),
            "{{files}}/chatgpt".to_owned(),
        ),
        (
            "GITHUB_COPILOT_TOKEN_DIR".to_owned(),
            "{{files}}/copilot".to_owned(),
        ),
        ("MOCK_BASE".to_owned(), "{{upstream}}/v1".to_owned()),
    ]);
    decode(files, BTreeMap::new(), environment).unwrap()
}

fn rejected_message(outcome: Result<Case, OracleError>) -> String {
    let error = outcome.expect_err("the case is rejected");
    let OracleError::CaseInvalid { message, .. } = error else {
        panic!("expected a case error, got {error:?}");
    };
    message
}

fn one_file(destination: &str, body: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(destination.to_owned(), body.to_owned())])
}

fn many_files(count: usize) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for index in 0..count {
        files.insert(format!("tokens/{index}.json"), "{}".to_owned());
    }
    files
}

fn body_with_size(bytes: usize) -> String {
    let header = "{}";
    let mut body = String::from(header);
    body.push_str(&" ".repeat(bytes.saturating_sub(header.len())));
    body
}

fn body_files(bytes: usize) -> BTreeMap<String, String> {
    one_file("tokens/body.json", &body_with_size(bytes))
}

fn files_at_total_limit() -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    for index in 0..4_usize {
        files.insert(format!("tokens/{index}.json"), body_with_size(64 * 1024));
    }
    files
}

fn files_past_total_limit() -> BTreeMap<String, String> {
    let mut files = files_at_total_limit();
    files.insert("tokens/extra.json".to_owned(), "x".to_owned());
    files
}

fn destination_with_size(bytes: usize) -> BTreeMap<String, String> {
    let stem = "a".repeat(bytes.saturating_sub(".json".len()));
    one_file(&format!("{stem}.json"), "{}")
}

fn destination_with_components(count: usize) -> BTreeMap<String, String> {
    let names = (0..count)
        .map(|index| index.to_string())
        .collect::<Vec<_>>();
    one_file(&format!("{}.json", names.join("/")), "{}")
}

fn assert_token_tree(directory: &Path) {
    let read = |name: &str| fs::read_to_string(directory.join(name)).unwrap();
    assert_eq!(read("chatgpt/auth.json"), CHATGPT_AUTH);
    assert_eq!(read("copilot/access-token"), COPILOT_ACCESS_TOKEN);
    assert_eq!(
        read("copilot/api-key.json"),
        COPILOT_API_KEY.replace("{{upstream}}", UPSTREAM)
    );
}

#[test]
fn writes_each_gateways_files_with_the_mock_url() {
    let case = decode_token_case();
    let root = tempfile::tempdir().unwrap();
    let gateway_files = write(root.path(), &case, UPSTREAM).unwrap();
    assert_eq!(gateway_files.litellm, root.path().join("litellm-files"));
    assert_eq!(
        gateway_files.betterlite,
        root.path().join("betterlite-files")
    );
    assert_token_tree(&gateway_files.litellm);
    assert_token_tree(&gateway_files.betterlite);
}

#[test]
fn keeps_litellm_writes_out_of_the_betterlite_copy() {
    let case = decode_token_case();
    let root = tempfile::tempdir().unwrap();
    let gateway_files = write(root.path(), &case, UPSTREAM).unwrap();
    let refreshed = gateway_files.litellm.join("copilot/access-token");
    fs::write(&refreshed, "refreshed").unwrap();
    assert_eq!(
        fs::read_to_string(gateway_files.betterlite.join("copilot/access-token")).unwrap(),
        COPILOT_ACCESS_TOKEN
    );
}

#[test]
fn hands_each_gateway_its_own_files_directory() {
    let case = decode_token_case();
    let root = tempfile::tempdir().unwrap();
    let gateway_files = write(root.path(), &case, UPSTREAM).unwrap();
    let litellm_env = child_environment(&case, true, UPSTREAM, &gateway_files.litellm).unwrap();
    let betterlite_env =
        child_environment(&case, false, UPSTREAM, &gateway_files.betterlite).unwrap();
    let litellm_dir = gateway_files.litellm.to_str().unwrap();
    let betterlite_dir = gateway_files.betterlite.to_str().unwrap();
    assert_eq!(
        litellm_env["CHATGPT_TOKEN_DIR"],
        format!("{litellm_dir}/chatgpt")
    );
    assert_eq!(
        litellm_env["GITHUB_COPILOT_TOKEN_DIR"],
        format!("{litellm_dir}/copilot")
    );
    assert_eq!(
        betterlite_env["CHATGPT_TOKEN_DIR"],
        format!("{betterlite_dir}/chatgpt")
    );
    assert_eq!(
        betterlite_env["GITHUB_COPILOT_TOKEN_DIR"],
        format!("{betterlite_dir}/copilot")
    );
    assert_ne!(
        litellm_env["CHATGPT_TOKEN_DIR"],
        betterlite_env["CHATGPT_TOKEN_DIR"]
    );
}

#[test]
fn replaces_the_upstream_placeholder_in_the_env_as_before() {
    let case = decode_token_case();
    let root = tempfile::tempdir().unwrap();
    let gateway_files = write(root.path(), &case, UPSTREAM).unwrap();
    let environment = child_environment(&case, true, UPSTREAM, &gateway_files.litellm).unwrap();
    assert_eq!(environment["MOCK_BASE"], format!("{UPSTREAM}/v1"));
}

#[test]
fn gives_both_gateways_the_signers_idp_metadata_for_the_saml_marker() {
    sync_litellm(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")).unwrap();
    let environment = BTreeMap::from([(
        "SAML_IDP_METADATA_XML".to_owned(),
        METADATA_MARKER.to_owned(),
    )]);
    let case = decode(BTreeMap::new(), BTreeMap::new(), environment).unwrap();
    let files = Path::new("/files");
    let litellm_env = child_environment(&case, true, UPSTREAM, files).unwrap();
    let betterlite_env = child_environment(&case, false, UPSTREAM, files).unwrap();
    let directory = SamlSigner::new().directory;
    let certificate = fs::read_to_string(directory.join("cert.pem")).unwrap();
    let body = certificate
        .lines()
        .filter(|line| !line.contains("CERTIFICATE"))
        .collect::<String>();
    assert!(litellm_env["SAML_IDP_METADATA_XML"].contains(&format!("<X509Certificate>{body}<")));
    assert_eq!(
        litellm_env["SAML_IDP_METADATA_XML"],
        betterlite_env["SAML_IDP_METADATA_XML"]
    );
}

#[test]
fn groups_cases_with_different_files_apart() {
    let first = decode_token_case();
    let repeated = decode_token_case();
    let mut other_files = first.files.clone();
    other_files.insert(
        "copilot/access-token".to_owned(),
        "another-token".to_owned(),
    );
    let other = decode(other_files, BTreeMap::new(), first.env.clone()).unwrap();
    assert_eq!(group_key(&first), group_key(&repeated));
    assert_ne!(group_key(&first), group_key(&other));
}

#[rstest]
#[case::absolute("/etc/token.json")]
#[case::drive_absolute("C:/token.json")]
#[case::drive_relative("C:token.json")]
#[case::backslash("tokens\\access-token")]
#[case::nul_byte("tokens/access\0token")]
#[case::empty_component("tokens//access-token")]
#[case::trailing_separator("tokens/access-token/")]
#[case::dot("tokens/./access-token")]
#[case::dot_dot("tokens/../access-token")]
#[case::parent("../access-token")]
#[case::empty("")]
fn rejects_unsafe_files_destinations(#[case] destination: &str) {
    let outcome = decode(
        one_file(destination, "token"),
        BTreeMap::new(),
        BTreeMap::new(),
    );
    let message = rejected_message(outcome);
    assert!(message.starts_with("files["), "{message}");
}

#[rstest]
#[case::sixteen_files(many_files(16), true)]
#[case::seventeen_files(many_files(17), false)]
#[case::body_at_limit(body_files(64 * 1024), true)]
#[case::body_past_limit(body_files(64 * 1024 + 1), false)]
#[case::total_at_limit(files_at_total_limit(), true)]
#[case::total_past_limit(files_past_total_limit(), false)]
#[case::destination_at_limit(destination_with_size(512), true)]
#[case::destination_past_limit(destination_with_size(513), false)]
#[case::eight_components(destination_with_components(8), true)]
#[case::nine_components(destination_with_components(9), false)]
fn enforces_files_limits(#[case] files: BTreeMap<String, String>, #[case] accepted: bool) {
    let outcome = decode(files, BTreeMap::new(), BTreeMap::new());
    if accepted {
        let case = outcome.expect("the files stay within the limits");
        assert!(!case.files.is_empty());
    } else {
        let message = rejected_message(outcome);
        assert!(message.starts_with("files"), "{message}");
    }
}

#[test]
fn rejects_destinations_nested_under_another_file() {
    let files = BTreeMap::from([
        ("tokens".to_owned(), "{}".to_owned()),
        ("tokens/extra.json".to_owned(), "{}".to_owned()),
    ]);
    let message = rejected_message(decode(files, BTreeMap::new(), BTreeMap::new()));
    assert!(message.contains("collides"), "{message}");
}

#[test]
fn config_files_keep_the_yaml_extension_rule() {
    let config_files = one_file("chatgpt/auth.json", "{}");
    let outcome = decode(BTreeMap::new(), config_files, BTreeMap::new());
    let message = rejected_message(outcome);
    assert!(
        message.starts_with("config_files[chatgpt/auth.json]"),
        "{message}"
    );
}

#[test]
fn rejects_a_files_placeholder_without_files() {
    let env = BTreeMap::from([(
        "CHATGPT_TOKEN_DIR".to_owned(),
        "{{files}}/chatgpt".to_owned(),
    )]);
    let error = decode(BTreeMap::new(), BTreeMap::new(), env).expect_err("the env names {{files}}");
    assert!(error.to_string().contains("<files>"), "{error}");
    assert!(error.to_string().contains("{{files}}"), "{error}");
}

#[test]
fn leaves_the_environment_alone_without_files() {
    let env = BTreeMap::from([
        ("PLAIN".to_owned(), "kept".to_owned()),
        ("MOCK_BASE".to_owned(), "{{upstream}}/v1".to_owned()),
    ]);
    let case = decode(BTreeMap::new(), BTreeMap::new(), env).unwrap();
    let root = tempfile::tempdir().unwrap();
    let gateway_files = write(root.path(), &case, UPSTREAM).unwrap();
    let environment = child_environment(&case, true, UPSTREAM, &gateway_files.litellm).unwrap();
    let expected = BTreeMap::from([
        ("PLAIN".to_owned(), "kept".to_owned()),
        ("MOCK_BASE".to_owned(), format!("{UPSTREAM}/v1")),
    ]);
    assert_eq!(environment, expected);
}
