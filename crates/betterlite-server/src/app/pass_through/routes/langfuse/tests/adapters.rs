use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::Request;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::tls::Verification;
use betterlite_core::api::request_intake::settings::PlaintextDecryption;
use betterlite_core::api::request_setup_options::error::RequestSetupOptionsError;
use betterlite_core::api::request_setup_options::{RequestSetupOptions, RequestSetupSettings};
use betterlite_db::budget_permission_rows::JsonData;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_server_passthrough::langfuse_passthrough::{
    KeyAuthPort as _, LoggingSettingsError, LoggingSettingsPort as _, SecretPort as _,
    UrlGuardPort as _,
};
use rstest::rstest;

use super::super::adapters::{CallbackVarsAdapter, SecretAdapter};
use super::{PRIVATE_ADDRESS, PUBLIC_ADDRESS, guard, loaded};
use crate::app::pass_through::ports::vertex::KeyAuthAdapter;
use crate::routes::tests::state_for;

// base64 of pk-lf-client:sk-langfuse-master, the header a Langfuse SDK sends
const SDK_AUTHORIZATION: &str = "Basic cGstbGYtY2xpZW50OnNrLWxhbmdmdXNlLW1hc3Rlcg==";

fn key_auth() -> KeyAuthAdapter {
    KeyAuthAdapter {
        state: state_for(&loaded(
            "general_settings:\n  master_key: sk-langfuse-master\n",
        )),
    }
}

fn sdk_request() -> Request {
    Request::builder()
        .method("GET")
        .uri("/langfuse/api/public/projects")
        .header("authorization", SDK_AUTHORIZATION)
        .body(Body::empty())
        .unwrap()
}

// B8292 already wrote the Bearer prefix, so a second one would make the master key unknown
#[tokio::test]
async fn key_auth_hands_the_bearer_key_through_untouched() {
    let mut request = sdk_request();

    let token = key_auth()
        .authenticate("Bearer sk-langfuse-master", &mut request)
        .await
        .unwrap();

    let seen = serde_json::to_value(&token).unwrap();
    assert_eq!(seen["api_key"], "litellm_proxy_master_key");
    assert_eq!(request.headers()["authorization"], SDK_AUTHORIZATION);
}

#[tokio::test]
async fn key_auth_returns_the_key_check_failure_unchanged() {
    let mut request = sdk_request();

    let exception = key_auth()
        .authenticate("Bearer sk-langfuse-wrong", &mut request)
        .await
        .unwrap_err();

    assert_eq!(exception.message, "No connected db.");
}

fn secret_adapter() -> SecretAdapter {
    SecretAdapter {
        secrets: Arc::new(SecretLookup::environment_only()),
        environment: BTreeMap::from([
            ("LANGFUSE_PUBLIC_KEY".to_owned(), "pk-lf-oracle".to_owned()),
            ("LANGFUSE_SECRET_KEY".to_owned(), "true".to_owned()),
        ]),
    }
}

#[rstest]
#[case::text("LANGFUSE_PUBLIC_KEY", Some("pk-lf-oracle"))]
#[case::python_bool("LANGFUSE_SECRET_KEY", Some("True"))]
#[case::missing("LANGFUSE_HOST", None)]
fn secret_adapter_reads_the_value_the_basic_header_prints(
    #[case] name: &str,
    #[case] expected: Option<&str>,
) {
    let found = secret_adapter().get_secret(name).unwrap();

    assert_eq!(found.as_deref(), expected);
}

#[test]
fn secret_adapter_keeps_the_lookup_error() {
    let failure = secret_adapter()
        .get_secret("oidc/circleci/langfuse")
        .unwrap_err();

    assert!(matches!(failure, SecretLookupError::CircleCiTokenMissing));
}

#[tokio::test]
async fn url_guard_pins_a_public_http_host_and_keeps_its_host_header() {
    let checked = guard("{}", &Verification::Enabled, PUBLIC_ADDRESS)
        .validate_url("http://langfuse.example:3000/api/public/projects")
        .await
        .unwrap();

    assert_eq!(
        checked,
        (
            "http://93.184.216.34:3000/api/public/projects".to_owned(),
            "langfuse.example:3000".to_owned()
        )
    );
}

#[tokio::test]
async fn url_guard_answers_the_blocked_address_text_for_a_private_host() {
    let failure = guard("{}", &Verification::Enabled, PRIVATE_ADDRESS)
        .validate_url("http://langfuse.example/api/public/projects")
        .await
        .unwrap_err();

    assert_eq!(
        failure.to_string(),
        "URL targets a blocked address (10.0.0.5). If this is a legitimate internal service, add the host to `user_url_allowed_hosts` in litellm_settings."
    );
}

fn callback_vars_adapter() -> CallbackVarsAdapter<(), PlaintextDecryption, BTreeMap<String, String>>
{
    CallbackVarsAdapter {
        setup: RequestSetupOptions {
            settings: RequestSetupSettings {
                callback_disabling: false,
                missing_session_id: None,
                otel_v2_enabled: false,
                default_team_settings: Vec::new(),
                allowed_hosts: Vec::new(),
            },
            session_ids: (),
            decryption: PlaintextDecryption,
            environment: BTreeMap::new(),
        },
    }
}

fn key_with(fields: &str) -> UserAPIKeyAuth {
    let parsed: BTreeMap<String, JsonData> = serde_json::from_str(fields).unwrap();
    UserAPIKeyAuth::construct(AuthInput::Dict(parsed)).unwrap()
}

#[rstest]
#[case::no_settings(r#"{"api_key": "sk-test"}"#, &[])]
#[case::settings_without_callback_vars(
    r#"{"api_key": "sk-test", "team_id": "team-lf", "team_metadata": {"callback_settings": {"success_callback": ["langfuse"]}}}"#,
    &[]
)]
#[case::key_logging(
    r#"{"api_key": "sk-test", "metadata": {"logging": [{"callback_name": "langfuse", "callback_type": "success", "callback_vars": {"langfuse_public_key": "pk-lf-key", "langfuse_secret_key": "sk-lf-key"}}]}}"#,
    &[("langfuse_public_key", "pk-lf-key"), ("langfuse_secret_key", "sk-lf-key")]
)]
fn callback_vars_adapter_returns_the_settings_callback_vars(
    #[case] fields: &str,
    #[case] expected: &[(&str, &str)],
) {
    let found = callback_vars_adapter()
        .callback_vars(&key_with(fields))
        .unwrap();

    let wanted: HashMap<String, String> = expected
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    assert_eq!(found, (!wanted.is_empty()).then_some(wanted));
}

// TeamCallbackMetadata's validator raises for a stored variable that is no dynamic callback parameter
#[test]
fn callback_vars_adapter_keeps_the_stored_settings_error() {
    let key = key_with(
        r#"{"api_key": "sk-test", "team_metadata": {"callback_settings": {"callback_vars": {"not_a_callback_param": "x"}}}}"#,
    );

    let failure = callback_vars_adapter().callback_vars(&key).unwrap_err();

    assert!(matches!(
        failure,
        LoggingSettingsError::Setup(RequestSetupOptionsError::CallbackSettingsVariable { ref name })
            if name == "not_a_callback_param"
    ));
}
