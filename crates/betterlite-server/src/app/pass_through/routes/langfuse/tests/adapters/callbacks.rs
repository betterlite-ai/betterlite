use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_core::api::request_principal_metadata::PrincipalFacts;
use betterlite_core::api::request_setup_options::callbacks::CallbackSettings;
use betterlite_core::api::request_setup_options::error::RequestSetupOptionsError;
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_db::stored_cipher::DbCipher;
use betterlite_models::decisions::Json;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secrets::secret_codec::OsNonces;
use betterlite_secrets::secret_codec::diagnostics::TracingDiagnostics;
use betterlite_server_management::team_callbacks::cipher::CallbackVarsCipher as _;
use betterlite_server_passthrough::langfuse_passthrough::LoggingSettingsPort as _;
use rstest::rstest;
use secrecy::SecretString;

use super::super::super::adapters::{CallbackVarsAdapter, LoggingSettings, SecretAdapter};
use super::super::loaded;

const TEAM_KEY: &str = r#"{"team_id":"blue"}"#;

fn auth(data: &str) -> UserAPIKeyAuth {
    let fields = serde_json::from_str::<BTreeMap<String, JsonData>>(data).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(fields)).unwrap()
}

struct FakeLogging(Option<CallbackSettings>);

impl LoggingSettings for FakeLogging {
    fn settings(
        &self,
        principal: &PrincipalFacts,
    ) -> Result<Option<CallbackSettings>, RequestSetupOptionsError> {
        assert_eq!(principal.team_id.as_deref(), Some("blue"));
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
fn callback_vars_follow_the_authenticated_key(
    #[case] settings: Option<CallbackSettings>,
    #[case] expected: Option<HashMap<String, String>>,
) {
    let adapter = CallbackVarsAdapter {
        source: FakeLogging(settings),
    };
    assert_eq!(adapter.callback_vars(&auth(TEAM_KEY)), expected);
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

fn secrets() -> SecretAdapter {
    SecretAdapter {
        secrets: Arc::new(SecretLookup::environment_only()),
        environment: Arc::new(BTreeMap::from([(
            "BLUE_KEY".to_owned(),
            "pk-blue".to_owned(),
        )])),
    }
}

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
fn callback_source_precedence(#[case] data: &str, #[case] expected: Option<&str>) {
    let adapter = CallbackVarsAdapter::from_config(&loaded(TEAMS), secrets());
    let vars = adapter.callback_vars(&auth(data));

    assert_eq!(
        vars,
        expected.map(|value| HashMap::from([("langfuse_public_key".to_owned(), value.to_owned())]))
    );
}

#[test]
fn stored_callback_credentials_are_decrypted_with_the_config_cipher() {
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
    let adapter = CallbackVarsAdapter::from_config(&config, secrets());

    assert_eq!(
        adapter.callback_vars(&key).unwrap()["langfuse_secret_key"],
        "sk-stored"
    );
}
