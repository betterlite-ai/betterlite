#![cfg(test)]

use std::collections::BTreeMap;
use std::error::Error as _;
use std::ffi::CStr;
use std::sync::Arc;

use betterlite_config::ptu_pricing::PTU_COST_ATTRIBUTION_ENV_VAR;
use betterlite_secret_managers::custom_interface::{
    CustomParams, CustomSecretError, CustomSecretManager as _, CustomSecretOperation, CustomValue,
};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::protocols::{
    AzureKeyVaultClient as _, GoogleKmsClient as _,
};
use pyo3::types::{PyAnyMethods as _, PyBytes, PyModule};
use pyo3::{Bound, IntoPyObjectExt as _, Py, PyAny, Python};
use rstest::rstest;
use secrecy::ExposeSecret;
use tokio::sync::Mutex as AsyncMutex;

use super::clients::PythonClient;
use super::custom::PythonCustomManager;
use super::error::UserManagerError;
use super::{
    ManagerInputs, manager_state, parse_system, ptu_cost_flag, session_lookup, session_secrets,
};

const FAKES: &CStr = c"import enum
import json
import sys
import types


class System(enum.Enum):
    VAULT = 'hashicorp_vault'
    UNKNOWN = 'vault'


class Settings:
    def __init__(self, dump):
        self.dump = dump

    def model_dump_json(self):
        return self.dump


class Recorder:
    def __init__(self, answer=None, raises=None):
        self.answer = answer
        self.raises = raises
        self.calls = []

    def reply(self, *call):
        self.calls.append(list(call))
        if self.raises is not None:
            raise RuntimeError(self.raises)
        return self.answer


class Reader(Recorder):
    def sync_read_secret(self, secret_name):
        return self.reply('sync_read_secret', secret_name)

    def get_secret_from_google_secret_manager(self, secret_name):
        return self.reply('get_secret_from_google_secret_manager', secret_name)


class Answer:
    def __init__(self, value):
        self.value = value
        self.plaintext = value


class SecretClient(Recorder):
    def get_secret(self, name):
        return Answer(self.reply('get_secret', name))


SecretClient.__module__ = 'azure.keyvault.secrets._client'


class AzureLike(SecretClient):
    pass


AzureLike.__module__ = 'user_manager_fakes'


class KeyManagementServiceClient(Recorder):
    def decrypt(self, request):
        return Answer(self.reply('decrypt', request['name'], request['ciphertext'].decode()))


class AwsKms(Recorder):
    def decrypt(self, CiphertextBlob):
        return {'Plaintext': self.reply('decrypt', CiphertextBlob.decode())}


class Base:
    pass


class Custom(Recorder, Base):
    secret_manager_name = 'stand-in'

    def sync_read_secret(self, secret_name, optional_params):
        return self.reply('sync_read_secret', secret_name, json.dumps(optional_params, sort_keys=True))

    async def async_read_secret(self, secret_name, optional_params):
        return self.reply('async_read_secret', secret_name, json.dumps(optional_params, sort_keys=True))


def canonical(dump):
    return json.dumps(json.loads(dump), sort_keys=True)


def install(client, system, settings, kms):
    package = types.ModuleType('betterlite')
    package.secret_manager_client = client
    package._key_management_system = system
    package._key_management_settings = settings
    package._google_kms_resource_name = kms
    custom = types.ModuleType('betterlite.integrations.custom_secret_manager')
    custom.CustomSecretManager = Base
    sys.modules['betterlite'] = package
    sys.modules['betterlite.integrations.custom_secret_manager'] = custom


def install_from(client, system, settings, kms):
    scope = globals()
    install(eval(client, scope), eval(system, scope), eval(settings, scope), eval(kms, scope))
";

const NAME: &str = "os.environ/NAME";
const CIPHER: &str = "os.environ/CIPHER";
const FROM_ENV: &str = "from-env";
const FROM_MANAGER: &str = "from-manager";
// base64 of cipher-text
const CIPHER_TEXT: &str = "Y2lwaGVyLXRleHQ=";
const READ_ONLY: &str = r#"{"access_mode":"read_only"}"#;
const CUSTOM_DUMP: &str = r#"{"access_mode":"read_only","primary_secret_name":"primary","count":3,"below":-4,"tags":{"team":"a"},"hosted_keys":null,"flags":[true,null,"x"]}"#;

#[derive(Clone, Copy)]
enum Answer {
    Text(&'static str),
    Bytes(&'static [u8]),
    Nothing,
    Raises(&'static str),
}

#[derive(Clone, Copy)]
struct Manager {
    class: &'static str,
    answer: Answer,
    system: Option<&'static str>,
    settings: Option<&'static str>,
    kms_resource_name: Option<&'static str>,
}

struct Fixture {
    secrets: LiveSecrets,
    client: Py<PyAny>,
}

const VAULT: Manager = Manager {
    class: "Reader",
    answer: Answer::Text(FROM_MANAGER),
    system: Some("hashicorp_vault"),
    settings: Some("{}"),
    kms_resource_name: None,
};

fn fakes(py: Python<'_>) -> Bound<'_, PyModule> {
    PyModule::from_code(py, FAKES, c"user_manager_fakes.py", c"user_manager_fakes").unwrap()
}

fn client_object<'py>(
    fakes: &Bound<'py, PyModule>,
    class: &str,
    answer: Answer,
) -> Bound<'py, PyAny> {
    let py = fakes.py();
    let (value, raises) = match answer {
        Answer::Text(text) => (
            text.into_bound_py_any(py).unwrap(),
            py.None().into_bound(py),
        ),
        Answer::Bytes(bytes) => (PyBytes::new(py, bytes).into_any(), py.None().into_bound(py)),
        Answer::Nothing => (py.None().into_bound(py), py.None().into_bound(py)),
        Answer::Raises(message) => (
            py.None().into_bound(py),
            message.into_bound_py_any(py).unwrap(),
        ),
    };
    fakes
        .getattr(class)
        .unwrap()
        .call1((value, raises))
        .unwrap()
}

fn environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("NAME".to_owned(), FROM_ENV.to_owned()),
        ("CIPHER".to_owned(), CIPHER_TEXT.to_owned()),
    ])
}

fn live(state: ManagerState) -> LiveSecrets {
    let lookup = SecretLookup::environment_only();
    *lookup.manager.write().unwrap() = Some(Arc::new(state));
    LiveSecrets {
        lookup: Arc::new(lookup),
        environment: Arc::new(AsyncMutex::new(environment())),
    }
}

fn inputs(client: &Bound<'_, PyAny>, manager: Manager) -> ManagerInputs {
    ManagerInputs {
        client: Some(client.clone().unbind()),
        system: manager.system.map(|value| parse_system(value).unwrap()),
        settings: manager.settings.map(str::to_owned),
    }
}

// the fake package holds the KMS resource name and the CustomSecretManager base the reader imports
fn fixture(manager: Manager) -> Fixture {
    Python::initialize();
    Python::attach(|py| {
        let module = fakes(py);
        module
            .call_method1(
                "install",
                (py.None(), py.None(), py.None(), manager.kms_resource_name),
            )
            .unwrap();
        let client = client_object(&module, manager.class, manager.answer);
        let built = manager_state(inputs(&client, manager)).unwrap();
        Fixture {
            secrets: live(built),
            client: client.unbind(),
        }
    })
}

fn calls(client: &Py<PyAny>) -> Vec<Vec<Option<String>>> {
    Python::attach(|py| client.bind(py).getattr("calls").unwrap().extract().unwrap())
}

fn call(parts: &[Option<&str>]) -> Vec<Option<String>> {
    parts.iter().map(|part| part.map(str::to_owned)).collect()
}

async fn text(secrets: &LiveSecrets, name: &str) -> Option<String> {
    secrets
        .secret_str(name)
        .await
        .unwrap()
        .map(|secret| secret.expose_secret().to_owned())
}

#[tokio::test]
async fn user_manager_vault_reads_the_name_with_empty_settings() {
    let fixture = fixture(VAULT);
    assert_eq!(
        text(&fixture.secrets, NAME).await.as_deref(),
        Some(FROM_MANAGER)
    );
    assert_eq!(
        calls(&fixture.client),
        [call(&[Some("sync_read_secret"), Some("NAME")])]
    );
}

#[rstest]
#[case::name_left_out(r#"{"hosted_keys":["OTHER",7]}"#, FROM_ENV, 0)]
#[case::name_listed(r#"{"hosted_keys":["OTHER","NAME"]}"#, FROM_MANAGER, 1)]
#[case::read_only(READ_ONLY, FROM_MANAGER, 1)]
#[case::write_only(r#"{"access_mode":"write_only"}"#, FROM_ENV, 0)]
#[case::read_and_write(r#"{"access_mode":"read_and_write"}"#, FROM_MANAGER, 1)]
#[tokio::test]
async fn user_manager_settings_gate_the_read(
    #[case] settings: &'static str,
    #[case] expected: &str,
    #[case] reads: usize,
) {
    let fixture = fixture(Manager {
        settings: Some(settings),
        ..VAULT
    });
    assert_eq!(
        text(&fixture.secrets, NAME).await.as_deref(),
        Some(expected)
    );
    assert_eq!(calls(&fixture.client).len(), reads);
}

#[tokio::test]
async fn user_manager_no_settings_read_the_environment() {
    let fixture = fixture(Manager {
        settings: None,
        ..VAULT
    });
    assert_eq!(
        text(&fixture.secrets, NAME).await.as_deref(),
        Some(FROM_ENV)
    );
    assert!(calls(&fixture.client).is_empty());
}

#[rstest]
#[case::answers_none(Answer::Nothing)]
#[case::raises(Answer::Raises("NAME is not in the vault"))]
#[case::answers_bytes(Answer::Bytes(b"sk-from-manager"))]
#[tokio::test]
async fn user_manager_failed_read_reads_the_environment(#[case] answer: Answer) {
    let fixture = fixture(Manager { answer, ..VAULT });
    assert_eq!(
        text(&fixture.secrets, NAME).await.as_deref(),
        Some(FROM_ENV)
    );
    assert_eq!(calls(&fixture.client).len(), 1);
}

#[tokio::test]
async fn user_manager_literal_true_is_a_bool() {
    let fixture = fixture(Manager {
        answer: Answer::Text("True"),
        ..VAULT
    });
    assert_eq!(fixture.secrets.secret_bool(NAME).await.unwrap(), Some(true));
    assert_eq!(text(&fixture.secrets, NAME).await, None);
}

#[rstest]
#[case::manager_true_env_unset(Answer::Text("True"), None, true)]
#[case::manager_false_over_env_true(Answer::Text("False"), Some("true"), false)]
#[case::manager_none_env_true(Answer::Nothing, Some("true"), true)]
#[case::manager_raises_env_unset(Answer::Raises("gone"), None, false)]
#[tokio::test]
async fn user_manager_ptu_flag_reads_the_client_while_the_caller_holds_the_gil(
    #[case] answer: Answer,
    #[case] env_value: Option<&str>,
    #[case] expected: bool,
) {
    let fixture = fixture(Manager { answer, ..VAULT });
    let mut variables = environment();
    if let Some(value) = env_value {
        variables.insert(PTU_COST_ATTRIBUTION_ENV_VAR.to_owned(), value.to_owned());
    }
    let flag = Python::attach(|_py| ptu_cost_flag(&fixture.secrets.lookup, &variables));
    assert_eq!(flag, expected);
    assert_eq!(
        calls(&fixture.client),
        [call(&[
            Some("sync_read_secret"),
            Some(PTU_COST_ATTRIBUTION_ENV_VAR)
        ])]
    );
}

#[rstest]
#[case::no_system(None, "{}")]
#[case::name_left_out(None, r#"{"hosted_keys":["OTHER"]}"#)]
#[case::other_system(Some("google_kms"), "{}")]
#[tokio::test]
async fn user_manager_azure_class_reads_by_class(
    #[case] system: Option<&'static str>,
    #[case] settings: &'static str,
) {
    let fixture = fixture(Manager {
        class: "SecretClient",
        answer: Answer::Text(FROM_MANAGER),
        system,
        settings: Some(settings),
        kms_resource_name: None,
    });
    assert_eq!(
        text(&fixture.secrets, NAME).await.as_deref(),
        Some(FROM_MANAGER)
    );
    assert_eq!(
        calls(&fixture.client),
        [call(&[Some("get_secret"), Some("NAME")])]
    );
}

// the second case is docs/deviations/B10519.yaml's: LiteLLM reads os.getenv for a name hosted_keys leaves out
#[rstest]
#[case::every_name("{}")]
#[case::name_left_out(r#"{"hosted_keys":["OTHER"]}"#)]
#[tokio::test]
async fn user_manager_azure_system_reads_any_object(#[case] settings: &'static str) {
    let fixture = fixture(Manager {
        class: "AzureLike",
        system: Some("azure_key_vault"),
        settings: Some(settings),
        ..VAULT
    });
    assert_eq!(
        text(&fixture.secrets, NAME).await.as_deref(),
        Some(FROM_MANAGER)
    );
    assert_eq!(
        calls(&fixture.client),
        [call(&[Some("get_secret"), Some("NAME")])]
    );
}

#[rstest]
#[case::named(Some("projects/p/keyRings/r/cryptoKeys/k"), None)]
#[case::by_system(Some("projects/p/keyRings/r/cryptoKeys/k"), Some("google_kms"))]
#[case::unset(None, None)]
#[tokio::test]
async fn user_manager_google_kms_decrypts_the_environment_value(
    #[case] resource: Option<&'static str>,
    #[case] system: Option<&'static str>,
) {
    let fixture = fixture(Manager {
        class: "KeyManagementServiceClient",
        answer: Answer::Bytes(b"plain"),
        system,
        settings: Some("{}"),
        kms_resource_name: resource,
    });
    assert_eq!(
        text(&fixture.secrets, CIPHER).await.as_deref(),
        Some("plain")
    );
    assert_eq!(
        calls(&fixture.client),
        [call(&[Some("decrypt"), resource, Some("cipher-text")])]
    );
}

#[tokio::test]
async fn user_manager_google_kms_class_under_azure_reads_azure() {
    let fixture = fixture(Manager {
        class: "KeyManagementServiceClient",
        answer: Answer::Bytes(b"plain"),
        system: Some("azure_key_vault"),
        settings: Some("{}"),
        kms_resource_name: None,
    });
    assert_eq!(
        text(&fixture.secrets, CIPHER).await.as_deref(),
        Some(CIPHER_TEXT)
    );
    assert!(calls(&fixture.client).is_empty());
}

#[tokio::test]
async fn user_manager_aws_kms_decrypts_and_strips() {
    let fixture = fixture(Manager {
        class: "AwsKms",
        answer: Answer::Bytes(b"  plain \n"),
        system: Some("aws_kms"),
        settings: Some("{}"),
        kms_resource_name: None,
    });
    assert_eq!(
        text(&fixture.secrets, CIPHER).await.as_deref(),
        Some("plain")
    );
    assert_eq!(
        calls(&fixture.client),
        [call(&[Some("decrypt"), Some("cipher-text")])]
    );
}

#[rstest]
#[case::google_secret_manager("google_secret_manager", "get_secret_from_google_secret_manager")]
#[case::cyberark("cyberark", "sync_read_secret")]
#[tokio::test]
async fn user_manager_reader_calls_its_method(#[case] system: &'static str, #[case] method: &str) {
    let fixture = fixture(Manager {
        system: Some(system),
        ..VAULT
    });
    assert_eq!(
        text(&fixture.secrets, NAME).await.as_deref(),
        Some(FROM_MANAGER)
    );
    assert_eq!(
        calls(&fixture.client),
        [call(&[Some(method), Some("NAME")])]
    );
}

#[tokio::test]
async fn user_manager_custom_reads_an_instance_of_the_base() {
    let fixture = fixture(Manager {
        class: "Custom",
        answer: Answer::Text(FROM_MANAGER),
        system: Some("custom"),
        settings: Some(CUSTOM_DUMP),
        kms_resource_name: None,
    });
    assert_eq!(
        text(&fixture.secrets, NAME).await.as_deref(),
        Some(FROM_MANAGER)
    );
    let expected = Python::attach(|py| {
        let canonical = fakes(py).call_method1("canonical", (CUSTOM_DUMP,)).unwrap();
        canonical.extract::<String>().unwrap()
    });
    assert_eq!(
        calls(&fixture.client),
        [call(&[
            Some("sync_read_secret"),
            Some("NAME"),
            Some(expected.as_str())
        ])]
    );
}

#[rstest]
#[case::other_class("custom", "Reader")]
#[case::secret_manager("aws_secret_manager", "Reader")]
#[case::local("local", "Reader")]
#[case::no_system("", "Custom")]
#[tokio::test]
async fn user_manager_unread_systems(#[case] system: &'static str, #[case] class: &'static str) {
    let fixture = fixture(Manager {
        class,
        system: Some(system).filter(|name| !name.is_empty()),
        ..VAULT
    });
    let expected = (system != "aws_secret_manager").then_some(FROM_ENV);
    assert_eq!(text(&fixture.secrets, NAME).await.as_deref(), expected);
    assert!(calls(&fixture.client).is_empty());
}

#[rstest]
#[case::not_a_dump("[]")]
#[case::wrong_mode(r#"{"access_mode":"read"}"#)]
#[case::float_in_dump(r#"{"hosted_keys":["NAME",0.5]}"#)]
#[case::int_past_i64(r#"{"hosted_keys":[18446744073709551615]}"#)]
fn user_manager_inputs_outside_the_types_build_no_state(#[case] settings: &'static str) {
    Python::initialize();
    let client = Python::attach(|py| client_object(&fakes(py), "Reader", Answer::Nothing).unbind());
    let manager = Manager {
        settings: Some(settings),
        ..VAULT
    };
    let built = Python::attach(|py| manager_state(inputs(client.bind(py), manager)));
    assert!(matches!(built, Err(UserManagerError::Settings { .. })));
}

#[test]
fn user_manager_unknown_system_value_is_named() {
    let Err(UserManagerError::System { value, .. }) = parse_system("vault") else {
        panic!("vault parsed as a KeyManagementSystem");
    };
    assert_eq!(value, "vault");
}

#[tokio::test]
async fn user_manager_no_client_reads_the_environment() {
    let built = manager_state(ManagerInputs {
        client: None,
        system: Some(parse_system("hashicorp_vault").unwrap()),
        settings: Some("{}".to_owned()),
    })
    .unwrap();
    assert_eq!(text(&live(built), NAME).await.as_deref(), Some(FROM_ENV));
}

#[rstest]
#[case::answers_bytes(Answer::Bytes(b"sk-from-manager"), "bytes")]
#[case::raises(Answer::Raises("NAME is not in the vault"), "NAME is not in the vault")]
#[tokio::test]
async fn user_manager_errors_name_the_failure_and_never_the_value(
    #[case] answer: Answer,
    #[case] named: &str,
) {
    Python::initialize();
    let reader = Python::attach(|py| PythonClient {
        object: Arc::new(client_object(&fakes(py), "SecretClient", answer).unbind()),
        kms_resource_name: None,
    });
    let error = reader.get_secret("NAME").await.unwrap_err();
    let source = error.source().unwrap().to_string();
    assert!(source.contains(named), "{source}");
    assert!(!source.contains("sk-from-manager"), "{source}");
}

#[test]
fn user_manager_kms_resource_name_is_empty_when_unset() {
    Python::initialize();
    let reader = Python::attach(|py| PythonClient {
        object: Arc::new(py.None()),
        kms_resource_name: None,
    });
    assert_eq!(reader.resource_name(), "");
}

#[rstest]
#[case::answers(Answer::Text(FROM_MANAGER), Some(FROM_MANAGER))]
#[case::answers_none(Answer::Nothing, None)]
#[tokio::test]
async fn user_manager_custom_async_read_runs_the_coroutine(
    #[case] answer: Answer,
    #[case] expected: Option<&str>,
) {
    Python::initialize();
    let (manager, client) = Python::attach(|py| {
        let client = client_object(&fakes(py), "Custom", answer);
        let manager = PythonCustomManager {
            object: Arc::new(client.clone().unbind()),
            name: "stand-in".to_owned(),
        };
        (manager, client.unbind())
    });
    let params = CustomParams::from([("count".to_owned(), CustomValue::Integer(3))]);
    let read = manager
        .async_read_secret("NAME", Some(&params))
        .await
        .unwrap();
    assert_eq!(read.as_ref().map(ExposeSecret::expose_secret), expected);
    assert_eq!(
        calls(&client),
        [call(&[
            Some("async_read_secret"),
            Some("NAME"),
            Some(r#"{"count": 3}"#)
        ])]
    );
    assert_eq!(manager.secret_manager_name(), "stand-in");
}

#[tokio::test]
async fn user_manager_custom_raise_is_the_operation_failure() {
    Python::initialize();
    let manager = Python::attach(|py| PythonCustomManager {
        object: Arc::new(
            client_object(&fakes(py), "Custom", Answer::Raises("NAME is gone")).unbind(),
        ),
        name: "stand-in".to_owned(),
    });
    let error = manager.async_read_secret("NAME", None).await.unwrap_err();
    let CustomSecretError::Operation(failure) = error else {
        panic!("{error}");
    };
    assert_eq!(failure.operation, CustomSecretOperation::AsyncRead);
    assert_eq!(failure.exception_type, "RuntimeError");
    assert_eq!(failure.message, "NAME is gone");
}

const READER: &str = "Reader('from-manager')";
const MEMBER: &str = "System.VAULT";
const DUMP: &str = "Settings('{\"access_mode\": \"read_only\"}')";

fn install(client: &str, system: &str, settings: &str, kms: &str) {
    Python::initialize();
    Python::attach(|py| {
        fakes(py)
            .call_method1("install_from", (client, system, settings, kms))
            .unwrap();
    });
}

#[rstest]
#[case::resource_unset("None")]
#[case::resource_set("'projects/p'")]
#[tokio::test]
async fn user_manager_session_reads_the_package_attributes(#[case] kms: &str) {
    install(READER, MEMBER, DUMP, kms);
    let secrets = session_secrets(&environment());
    assert_eq!(text(&secrets, NAME).await.as_deref(), Some(FROM_MANAGER));
    assert!(secrets.lookup.manager.read().unwrap().is_some());
}

#[rstest]
#[case::no_client("None", MEMBER, DUMP, "None")]
#[case::unknown_system(READER, "System.UNKNOWN", DUMP, "None")]
#[case::system_without_value(READER, "'hashicorp_vault'", DUMP, "None")]
#[case::settings_without_dump(READER, MEMBER, "'{}'", "None")]
#[case::resource_not_text("KeyManagementServiceClient()", MEMBER, DUMP, "7")]
fn user_manager_session_without_a_fitting_manager_reads_the_environment(
    #[case] client: &str,
    #[case] system: &str,
    #[case] settings: &str,
    #[case] kms: &str,
) {
    install(client, system, settings, kms);
    let lookup = session_lookup();
    assert!(lookup.manager.read().unwrap().is_none());
}

#[test]
fn user_manager_session_without_the_package_reads_the_environment() {
    Python::initialize();
    let lookup = session_lookup();
    assert!(lookup.manager.read().unwrap().is_none());
}
