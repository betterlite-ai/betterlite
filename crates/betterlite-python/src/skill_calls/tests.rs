#![cfg(test)]

use std::ffi::CStr;
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::get_runtime;
use rstest::rstest;
use secrecy::SecretString;

use betterlite_core::api::skills::get_delete::error::SkillAction;
use betterlite_error::error::class_message;
use betterlite_http_fixture::reply::reply;
use betterlite_http_fixture::request::Request;
use betterlite_http_fixture::server::serve;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::SyncSecretReader;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_test_ports::refused_port::RefusedPort;

use super::error::{NO_DATABASE, SkillFailure};
use super::session::{Mode, SkillCore};
use crate::user_secret_manager::{ManagerInputs, manager_state};

const KEY: &str = "ANTHROPIC_API_KEY";
const TOKEN: &str = "ANTHROPIC_AUTH_TOKEN";
const API_BASE: &str = "ANTHROPIC_API_BASE";
const BASE_URL: &str = "ANTHROPIC_BASE_URL";
const MANAGER_KEY: &str = "sk-manager-1";
const ENVIRONMENT_KEY: &str = "sk-environment";
const WITH_KEY: &str = r#"{"environment":{"ANTHROPIC_API_KEY":"sk-environment"}}"#;
const SKILL: &str = r#"{"id":"skill_1","created_at":"2025-01-01T00:00:00Z","display_title":"T","latest_version":"v1","source":"custom","type":"skill","updated_at":"2025-01-02T00:00:00Z"}"#;
const LISTED: &str = r#"{"data":[],"next_page":null,"has_more":false}"#;
const OBJECTS: &CStr = c"
class Vault:
    def __init__(self):
        self.answers = {}
        self.reads = []

    def sync_read_secret(self, secret_name):
        self.reads.append(secret_name)
        return self.answers.get(secret_name)

";

// a manager whose read panics, so the lookup's blocking task fails
struct Failing;

impl SyncSecretReader for Failing {
    fn sync_read_secret(&self, _secret_name: &str) -> Option<SecretString> {
        panic!("the reader stops")
    }
}

fn arguments(text: &str) -> IndexMap<String, Json> {
    serde_json::from_str(text).unwrap()
}

fn core() -> SkillCore {
    SkillCore::build(r#"{"environment":{}}"#, SecretLookup::environment_only())
        .ok()
        .unwrap()
}

fn refusal(failure: &SkillFailure) -> String {
    assert_eq!(class_name(&failure.class), "InternalServerError");
    assert_eq!(class_status(&failure.class), Some(500));
    let message = class_message(&failure.class);
    assert!(!message.contains(NO_DATABASE), "{message}");
    message
}

fn object(class: &str, answers: &[(&str, &str)]) -> Py<PyAny> {
    Python::initialize();
    Python::attach(|py| {
        let module = PyModule::from_code(py, OBJECTS, c"objects.py", c"objects").unwrap();
        let created = module.getattr(class).unwrap().call0().unwrap();
        let stored = created.getattr("answers").unwrap();
        for (name, value) in answers {
            stored.set_item(name, value).unwrap();
        }
        created.unbind()
    })
}

fn installed(state: ManagerState) -> SecretLookup {
    let lookup = SecretLookup::environment_only();
    *lookup.manager.write().unwrap() = Some(Arc::new(state));
    lookup
}

fn vault_session(client: &Py<PyAny>) -> SkillCore {
    let state = Python::attach(|py| {
        let inputs = ManagerInputs {
            client: client.clone_ref(py),
            system: Some("hashicorp_vault".to_owned()),
            settings: Some("{}".to_owned()),
            kms_resource_name: None,
            custom_base: py.None(),
        };
        manager_state(py, inputs).unwrap()
    });
    SkillCore::build(r#"{"environment":{}}"#, installed(state))
        .ok()
        .unwrap()
}

fn reads(client: &Py<PyAny>) -> Vec<String> {
    Python::attach(|py| {
        client
            .getattr(py, "reads")
            .unwrap()
            .extract::<Vec<String>>(py)
            .unwrap()
    })
}

fn header(request: &Request, name: &str) -> Option<String> {
    request.head.lines().find_map(|line| {
        let (field, value) = line.split_once(':')?;
        field
            .eq_ignore_ascii_case(name)
            .then(|| value.trim().to_owned())
    })
}

// one get call against a fixture that answers a skill, and the request it received
fn sent_get(session: &SkillCore, fields: &str) -> Request {
    let server = serve(reply("200 OK", &[], SKILL), Duration::ZERO).unwrap();
    let base = format!("http://{}", server.address);
    let request = format!(r#"{{"skill_id": "skill_1", "api_base": "{base}"{fields}}}"#);
    get_runtime()
        .block_on(session.skill(SkillAction::Get, arguments(&request)))
        .unwrap();
    server.finish().unwrap()
}

#[test]
fn a_get_call_for_an_http_provider_reaches_the_transport() {
    let closed = RefusedPort::bind().unwrap();
    let base = format!("http://{}", closed.address);
    let request = format!(r#"{{"skill_id": "s", "api_key": "sk-test", "api_base": "{base}"}}"#);
    let failure = get_runtime()
        .block_on(core().skill(SkillAction::Get, arguments(&request)))
        .err()
        .unwrap();
    refusal(&failure);
}

#[test]
fn a_create_call_for_an_http_provider_reaches_the_transport() {
    let closed = RefusedPort::bind().unwrap();
    let base = format!("http://{}", closed.address);
    let request =
        format!(r#"{{"display_title": "T", "api_key": "sk-test", "api_base": "{base}"}}"#);
    let failure = get_runtime()
        .block_on(core().execute(Mode::Create, (arguments(&request), Vec::new())))
        .err()
        .unwrap();
    refusal(&failure);
}

#[test]
fn a_list_call_for_an_http_provider_reaches_the_transport() {
    let closed = RefusedPort::bind().unwrap();
    let base = format!("http://{}", closed.address);
    let request = format!(r#"{{"source": "custom", "api_key": "sk-test", "api_base": "{base}"}}"#);
    let failure = get_runtime()
        .block_on(core().execute(Mode::List, (arguments(&request), Vec::new())))
        .err()
        .unwrap();
    refusal(&failure);
}

#[test]
fn a_hosted_call_answers_without_a_database() {
    let request = r#"{"skill_id": "s", "custom_llm_provider": "litellm_proxy"}"#;
    let failure = get_runtime()
        .block_on(core().skill(SkillAction::Get, arguments(request)))
        .err()
        .unwrap();
    assert_eq!(class_name(&failure.class), "APIConnectionError");
    assert!(class_message(&failure.class).contains(NO_DATABASE));
}

#[test]
fn register_adds_the_skill_classes() {
    Python::initialize();
    Python::attach(|py| {
        let module = PyModule::new(py, "probe").unwrap();
        super::register(&module).unwrap();
        assert!(module.hasattr("NativeSkillSession").unwrap());
        assert!(module.hasattr("NativeSkillError").unwrap());
    });
}

#[test]
fn manager_get_without_a_key_sends_the_manager_key() {
    let vault = object("Vault", &[(KEY, MANAGER_KEY)]);
    let request = sent_get(&vault_session(&vault), "");
    assert_eq!(header(&request, "x-api-key").as_deref(), Some(MANAGER_KEY));
    assert_eq!(reads(&vault), [KEY]);
}

#[test]
fn manager_changed_answer_reaches_the_next_session() {
    let vault = object("Vault", &[(KEY, MANAGER_KEY)]);
    let first = sent_get(&vault_session(&vault), "");
    Python::attach(|py| {
        let answers = vault.getattr(py, "answers").unwrap();
        answers.bind(py).set_item(KEY, "sk-manager-2").unwrap();
    });
    let second = sent_get(&vault_session(&vault), "");
    assert_eq!(header(&first, "x-api-key").as_deref(), Some(MANAGER_KEY));
    assert_eq!(
        header(&second, "x-api-key").as_deref(),
        Some("sk-manager-2")
    );
}

#[test]
fn manager_call_key_records_no_key_read() {
    let vault = object("Vault", &[(KEY, MANAGER_KEY)]);
    let request = sent_get(&vault_session(&vault), r#", "api_key": "sk-call""#);
    assert_eq!(header(&request, "x-api-key").as_deref(), Some("sk-call"));
    assert!(reads(&vault).is_empty());
}

#[test]
fn manager_empty_call_key_still_reads_the_key() {
    let vault = object("Vault", &[(KEY, MANAGER_KEY)]);
    let request = sent_get(&vault_session(&vault), r#", "api_key": """#);
    assert_eq!(header(&request, "x-api-key").as_deref(), Some(MANAGER_KEY));
    assert_eq!(reads(&vault), [KEY]);
}

#[test]
fn manager_token_is_read_only_when_the_key_answers_none() {
    let vault = object("Vault", &[(TOKEN, "tok-manager")]);
    let request = sent_get(&vault_session(&vault), "");
    let bearer = header(&request, "authorization");
    assert_eq!(bearer.as_deref(), Some("Bearer tok-manager"));
    assert_eq!(header(&request, "x-api-key"), None);
    assert_eq!(reads(&vault), [KEY, TOKEN]);
}

#[test]
fn manager_empty_key_answer_stops_the_token_read() {
    let vault = object("Vault", &[(KEY, ""), (TOKEN, "tok-manager")]);
    let request = sent_get(&vault_session(&vault), "");
    assert_eq!(header(&request, "x-api-key").as_deref(), Some(""));
    assert_eq!(reads(&vault), [KEY]);
}

#[rstest]
#[case::absent_base("", API_BASE, &[KEY, API_BASE])]
#[case::empty_base(r#", "api_base": """#, BASE_URL, &[KEY, API_BASE, BASE_URL])]
fn manager_call_without_a_base_reads_the_base_names(
    #[case] base_field: &str,
    #[case] answered: &str,
    #[case] expected: &[&str],
) {
    let server = serve(reply("200 OK", &[], SKILL), Duration::ZERO).unwrap();
    let base = format!("http://{}", server.address);
    let vault = object("Vault", &[(KEY, MANAGER_KEY), (answered, base.as_str())]);
    let request = format!(r#"{{"skill_id": "skill_1"{base_field}}}"#);
    get_runtime()
        .block_on(vault_session(&vault).skill(SkillAction::Get, arguments(&request)))
        .unwrap();
    let received = server.finish().unwrap();
    assert_eq!(received.line, "GET /v1/skills/skill_1 HTTP/1.1");
    assert_eq!(reads(&vault), expected);
}

#[rstest]
#[case::hosted(r#""custom_llm_provider": "litellm_proxy""#)]
#[case::without_skills_config(r#""custom_llm_provider": "openai""#)]
fn manager_call_off_the_anthropic_path_records_nothing(#[case] provider: &str) {
    let vault = object("Vault", &[(KEY, MANAGER_KEY)]);
    let request = format!(r#"{{"skill_id": "s", {provider}}}"#);
    let failure = get_runtime()
        .block_on(vault_session(&vault).skill(SkillAction::Get, arguments(&request)))
        .err()
        .unwrap();
    assert_eq!(class_name(&failure.class), "APIConnectionError");
    assert!(reads(&vault).is_empty());
}

#[rstest]
#[case::create(Mode::Create, SKILL, r#""display_title": "T""#)]
#[case::list(Mode::List, LISTED, r#""source": "custom""#)]
fn manager_create_and_list_send_the_manager_key(
    #[case] mode: Mode,
    #[case] body: &str,
    #[case] field: &str,
) {
    let vault = object("Vault", &[(KEY, MANAGER_KEY)]);
    let server = serve(reply("200 OK", &[], body), Duration::ZERO).unwrap();
    let base = format!("http://{}", server.address);
    let request = format!(r#"{{{field}, "api_base": "{base}"}}"#);
    let call = (arguments(&request), Vec::new());
    get_runtime()
        .block_on(vault_session(&vault).execute(mode, call))
        .unwrap();
    let received = server.finish().unwrap();
    assert_eq!(header(&received, "x-api-key").as_deref(), Some(MANAGER_KEY));
    assert_eq!(reads(&vault), [KEY]);
}

#[test]
fn manager_lookup_failure_names_the_variables_and_no_value() {
    Python::initialize();
    let state = ManagerState {
        client: SecretManagerClient::Vault(Arc::new(Failing)),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::HashicorpVault),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    };
    let session = SkillCore::build(WITH_KEY, installed(state)).ok().unwrap();
    let request = r#"{"skill_id": "s", "api_base": "http://127.0.0.1:9"}"#;
    let failure = get_runtime()
        .block_on(session.skill(SkillAction::Get, arguments(request)))
        .err()
        .unwrap();
    let message = class_message(&failure.class);
    assert!(message.contains(KEY), "{message}");
    assert!(!message.contains(ENVIRONMENT_KEY), "{message}");
}
