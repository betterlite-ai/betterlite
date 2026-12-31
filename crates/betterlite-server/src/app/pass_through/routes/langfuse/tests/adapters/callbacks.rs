use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use betterlite_auth::key_context::assemble::{AssembleInput, assemble};
use betterlite_auth::key_context::service::{AuthServiceEvent, AuthServiceSink};
use betterlite_auth::resolved_key::auth::{AuthInput, ParentOtelSpan, UserAPIKeyAuth};
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::request_setup_options::callbacks::CallbackSettings;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_logging::logging_success::ports::SuccessClock;
use betterlite_models::decisions::Json;
use betterlite_reporting::safe_proxy_config::{ConfigObject, ConfigValue};
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_read_dispatch::protocols::ManagerSecretReader;
use betterlite_secret_managers::secret_read_dispatch::protocols::ReaderFuture;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server_management::team_callbacks::cipher::CallbackVarsCipher as _;
use betterlite_server_passthrough::langfuse_passthrough::{LoggingSettingsPort as _, SecretPort};
use chrono::{DateTime, FixedOffset};
use indexmap::IndexMap;
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Builder;
use tracing::subscriber::with_default;

use super::super::super::adapters::{CallbackError, CallbackVarsAdapter, LoggingSettings};
use super::super::super::callbacks::variables;
use super::super::loaded;
use super::{install_manager, secret_adapter};

const TEAM_KEY: &str = r#"{"team_id":"blue"}"#;

fn auth(data: &str) -> UserAPIKeyAuth {
    let fields = serde_json::from_str::<BTreeMap<String, JsonData>>(data).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

struct FakeLogging(Option<CallbackSettings>);

#[async_trait]
impl LoggingSettings for FakeLogging {
    async fn settings(
        &self,
        principal: &PrincipalFacts,
    ) -> Result<Option<CallbackSettings>, CallbackError> {
        if principal.team_id.as_deref() != Some("blue") {
            return Err(CallbackError::TeamVariables);
        }
        Ok(self.0.clone())
    }
}

fn configured() -> CallbackSettings {
    let mut settings = CallbackSettings::default();
    settings.callback_vars.insert(
        "langfuse_host".to_owned(),
        SecretString::from("https://team.example"),
    );
    settings.callback_vars.insert(
        "langfuse_secret_key".to_owned(),
        SecretString::from("sk-team"),
    );
    settings
}

#[rstest]
#[case::absent(None, None)]
#[case::no_vars(Some(CallbackSettings::default()), None)]
#[case::vars(Some(configured()), Some(HashMap::from([
    ("langfuse_host".to_owned(), "https://team.example".to_owned()),
    ("langfuse_secret_key".to_owned(), "sk-team".to_owned()),
])))]
#[tokio::test]
async fn callback_vars_follow_the_authenticated_key(
    #[case] settings: Option<CallbackSettings>,
    #[case] expected: Option<HashMap<String, String>>,
) {
    let adapter = CallbackVarsAdapter {
        source: FakeLogging(settings),
    };
    let found = adapter.callback_vars(&auth(TEAM_KEY)).await;
    let values = found.map(|vars| {
        vars.into_iter()
            .map(|(key, value)| (key, value.expose_secret().to_owned()))
            .collect::<HashMap<_, _>>()
    });
    assert_eq!(values, expected);
}

const TEAMS: &str = "
litellm_settings:
  default_team_settings:
    - team_id: red
      langfuse_public_key: pk-red
    - team_id: blue
      success_callback: [langfuse]
      langfuse_public_key: pk-ignored
      callback_vars:
        langfuse_public_key: os.environ/BLUE_KEY
";

#[rstest]
#[case::key(
    r#"{"team_id":"blue","metadata":{"logging":[{"callback_name":"langfuse","callback_vars":{"langfuse_public_key":"pk-key"}}]},"team_metadata":{"logging":[{"callback_name":"langfuse","callback_vars":{"langfuse_public_key":"pk-team"}}]}}"#,
    Some("pk-key")
)]
#[case::team(
    r#"{"team_id":"blue","team_metadata":{"logging":[{"callback_name":"langfuse","callback_vars":{"langfuse_public_key":"pk-team"}}],"callback_settings":{"callback_vars":{"langfuse_public_key":"pk-old"}}}}"#,
    Some("pk-team")
)]
#[case::legacy(
    r#"{"team_id":"blue","team_metadata":{"callback_settings":{"callback_vars":{"langfuse_public_key":"pk-old"}}}}"#,
    Some("pk-old")
)]
#[case::inline(r#"{"team_id":"red"}"#, Some("pk-red"))]
#[case::nested(TEAM_KEY, Some("pk-blue"))]
#[case::other_team(r#"{"team_id":"green"}"#, None)]
#[case::no_identity("{}", None)]
#[case::empty_key_list(r#"{"team_id":"blue","metadata":{"logging":[]}}"#, None)]
#[case::naive_reset(
    r#"{"team_id":"blue","budget_reset_at":"2026-01-02T03:04:05"}"#,
    Some("pk-blue")
)]
#[tokio::test]
async fn callback_source_precedence(#[case] data: &str, #[case] expected: Option<&str>) {
    let env = BTreeMap::from([("BLUE_KEY".to_owned(), "pk-blue".to_owned())]);
    let mut secrets = secret_adapter();
    secrets.environment = Arc::new(env);
    let adapter = CallbackVarsAdapter::from_config(&loaded(TEAMS), Arc::new(secrets));
    let vars = adapter.callback_vars(&auth(data)).await;

    assert_eq!(vars.as_ref().map(IndexMap::len), expected.map(|_| 1_usize));
    assert_eq!(
        vars.as_ref()
            .and_then(|values| values.get("langfuse_public_key"))
            .map(SecretString::expose_secret),
        expected
    );
}

#[tokio::test]
async fn stored_callback_credentials_are_decrypted_with_the_config_cipher() {
    let config = loaded("general_settings: {master_key: sk-langfuse-master}");
    let cipher = DbCipher {
        settings: config.general_settings.cipher.clone(),
        nonces: OsNonces,
        diagnostics: TracingDiagnostics,
    };
    let metadata: Json = serde_json::from_str(
        r#"{"logging":[{"callback_name":"langfuse","callback_vars":{"langfuse_secret_key":"sk-stored"}}]}"#,
    ).unwrap();
    let encrypted = cipher.encrypt(&metadata).unwrap();
    assert_ne!(encrypted, metadata);
    let values = serde_json::from_value(serde_json::to_value(encrypted).unwrap()).unwrap();
    let key = UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::from([(
        "metadata".to_owned(),
        values,
    )])))
    .unwrap();
    let adapter = CallbackVarsAdapter::from_config(&config, Arc::new(secret_adapter()));

    assert_eq!(
        adapter.callback_vars(&key).await.unwrap()["langfuse_secret_key"].expose_secret(),
        "sk-stored"
    );
}

struct Events;

impl SuccessClock for Events {
    fn now(&self) -> DateTime<FixedOffset> {
        "2026-01-01T00:00:00Z".parse().unwrap()
    }
}

impl AuthServiceSink for Events {
    fn emit(&self, event: &AuthServiceEvent) {
        assert!(matches!(
            event.parent_otel_span,
            Some(ParentOtelSpan::Opaque)
        ));
    }
}

#[tokio::test]
async fn opaque_span_does_not_hide_team_metadata() {
    let fields = r#"{"team_metadata":{"callback_settings":{"callback_vars":{"langfuse_secret_key":"sk-blue"}}}}"#;
    let input = AssembleInput {
        user: None,
        api_key: &SecretString::from("gateway-key"),
        parent_otel_span: Some(ParentOtelSpan::Opaque),
        valid_token_dict: serde_json::from_str(fields).unwrap(),
        route: "/langfuse/api/public/projects",
        start_time: Events.now(),
        explicit_role: None,
    };
    let key = assemble(input, &Events, &Events).unwrap();
    let adapter = CallbackVarsAdapter::from_config(&loaded(TEAMS), Arc::new(secret_adapter()));
    assert_eq!(
        adapter.callback_vars(&key).await.unwrap()["langfuse_secret_key"].expose_secret(),
        "sk-blue"
    );
}

#[rstest]
#[case::manager_only("BLUE_KEY", None, 1)]
#[case::manager_wins("BLUE_KEY", Some("sk-env"), 1)]
#[case::prefixed("os.environ/BLUE_KEY", None, 1)]
#[case::leading_underscore("_blue2", None, 1)]
#[case::literal_key("sk-lf-literal", None, 0)]
#[case::invalid_prefixed_name("os.environ/sk-lf-literal", None, 0)]
#[case::url("https://host", None, 0)]
#[case::leading_digit("1BLUE_KEY", None, 0)]
#[case::path("oidc/circleci/project", None, 0)]
#[case::empty("", None, 0)]
#[tokio::test]
async fn team_secret_uses_the_configured_manager(
    #[case] value: &str,
    #[case] environment: Option<&str>,
    #[case] reads: usize,
) {
    let config = loaded(&format!(
        "litellm_settings:
  default_team_settings:
    - team_id: blue
      callback_vars:
        langfuse_secret_key: '{value}'"
    ));
    let mut secrets = secret_adapter();
    if let Some(key) = environment {
        secrets.environment = Arc::new(BTreeMap::from([("BLUE_KEY".to_owned(), key.to_owned())]));
    }
    let vault = Arc::new(TeamVault::default());
    install_manager(&secrets.secrets, Arc::<TeamVault>::clone(&vault));
    let adapter = CallbackVarsAdapter::from_config(&config, Arc::new(secrets));
    let vars = adapter.callback_vars(&auth(TEAM_KEY)).await.unwrap();
    assert_eq!(vault.0.load(Ordering::SeqCst), reads);
    let expected = if reads == 0 { value } else { "pk-blue" };
    assert_eq!(vars["langfuse_secret_key"].expose_secret(), expected);
}

#[derive(Default)]
struct TeamVault(AtomicUsize);

impl ManagerSecretReader for TeamVault {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            self.0.fetch_add(1, Ordering::SeqCst);
            matches!(secret_name, "BLUE_KEY" | "_blue2").then(|| SecretString::from("pk-blue"))
        })
    }
}

#[test]
fn manager_miss_keeps_literal_team_credentials_out_of_traces() {
    let literal = "PRIVATE_KEY_NOT_IN_VAULT";
    let config = loaded(&format!(
        "litellm_settings:
  default_team_settings:
    - team_id: blue
      callback_vars:
        langfuse_public_key: BLUE_KEY
        langfuse_secret_key: {literal}"
    ));
    let secrets = Arc::new(secret_adapter());
    install_manager(&secrets.secrets, Arc::new(TeamVault::default()));
    let adapter = CallbackVarsAdapter::from_config(&config, Arc::clone(&secrets));
    let log = tempfile::NamedTempFile::new().unwrap();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(Arc::new(log.reopen().unwrap()))
        .finish();
    let runtime = Builder::new_current_thread().enable_all().build().unwrap();
    let probe = with_default(subscriber, || {
        let vars = runtime
            .block_on(adapter.callback_vars(&auth(TEAM_KEY)))
            .unwrap();
        assert_eq!(vars["langfuse_public_key"].expose_secret(), "pk-blue");
        assert_eq!(vars["langfuse_secret_key"].expose_secret(), literal);
        runtime.block_on(secrets.get_secret("PROBE")).unwrap()
    });
    assert!(probe.is_none());
    let records = fs::read_to_string(log.path()).unwrap();
    assert!(records.contains("key=PROBE"));
    assert!(records.contains("Hashicorp Secret Manager for PROBE"));
    assert!(!records.contains(literal));
}

#[test]
fn unknown_callback_fields_are_named_even_for_null() {
    let vars = ConfigObject::from([("unsupported".to_owned(), ConfigValue::Null)]);
    let error = variables(&vars, false).unwrap_err();
    assert_eq!(
        error.to_string(),
        "unknown default_team_settings.callback_vars field unsupported"
    );
}

#[derive(Default)]
struct FailedLookup {
    wrong_name: AtomicBool,
}

#[async_trait]
impl SecretPort for FailedLookup {
    async fn get_secret(&self, name: &str) -> Result<Option<SecretString>, SecretLookupError> {
        self.wrong_name
            .fetch_or(name != "BLUE_KEY", Ordering::SeqCst);
        Err(SecretLookupError::EnvironmentVariableMissing {
            name: name.to_owned(),
        })
    }
}

#[tokio::test]
async fn failed_team_secret_cannot_be_forwarded_as_a_literal() {
    let mut adapter = CallbackVarsAdapter::from_config(&loaded(TEAMS), Arc::new(secret_adapter()));
    let lookup = Arc::new(FailedLookup::default());
    adapter.source.secrets = Arc::<FailedLookup>::clone(&lookup);
    let vars = adapter.callback_vars(&auth(TEAM_KEY)).await.unwrap();
    assert!(!lookup.wrong_name.load(Ordering::SeqCst));
    assert_eq!(vars.len(), 1);
    assert_eq!(vars["langfuse_host"].expose_secret(), "");
}
