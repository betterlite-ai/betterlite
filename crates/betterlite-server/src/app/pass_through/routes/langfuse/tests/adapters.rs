mod callbacks;
mod mount;
mod relay;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::extract::Request;
use betterlite_auth::auth_errors::conversion::AuthFailure;
use betterlite_auth::resolved_key::auth::{AuthInput, UserAPIKeyAuth};
use betterlite_config::tls::Verification;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::error::SecretLookupError;
use betterlite_secret_managers::secret_lookup::manager::ManagerState;
use betterlite_secret_managers::secret_read_dispatch::SecretManagerClient;
use betterlite_secret_managers::secret_read_dispatch::protocols::ManagerSecretReader;
use betterlite_secret_managers::secret_read_dispatch::protocols::ReaderFuture;
use betterlite_secret_managers::secret_read_dispatch::settings::SecretManagerSettings;
use betterlite_secret_managers::secret_types::{KeyManagementSystem, SecretAccessMode};
use betterlite_server_passthrough::langfuse_passthrough::{
    KeyAuthPort as _, SecretPort as _, UrlGuardPort as _,
};
use rstest::rstest;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::adapters::{KeyAuthAdapter, SecretAdapter};
use super::{PRIVATE_ADDRESS, PUBLIC_ADDRESS, guard, loaded};
use crate::app::pass_through::ports::vertex;
use crate::routes::tests::state_for;
use crate::vertex_passthrough_routes::deps::VertexKeyAuth;

// base64 of pk-lf-client:sk-langfuse-master, the header a Langfuse SDK sends
const SDK_AUTHORIZATION: &str = "Basic cGstbGYtY2xpZW50OnNrLWxhbmdmdXNlLW1hc3Rlcg==";

fn key_auth() -> KeyAuthAdapter {
    KeyAuthAdapter {
        auth: Arc::new(vertex::KeyAuthAdapter {
            state: state_for(&loaded(
                "general_settings:\n  master_key: sk-langfuse-master\n",
            )),
        }),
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

struct FakeAuth(Option<ProxyException>);

#[async_trait]
impl VertexKeyAuth for FakeAuth {
    async fn authenticate(
        &self,
        api_key: &SecretString,
        request: &mut Request,
    ) -> Result<UserAPIKeyAuth, AuthFailure> {
        assert_eq!(api_key.expose_secret(), "Bearer gateway-key");
        assert_eq!(request.headers()["authorization"], SDK_AUTHORIZATION);
        if let Some(exception) = &self.0 {
            return Err(AuthFailure::Proxy {
                exception: exception.clone(),
                invalid_virtual_key: true,
            });
        }
        Ok(UserAPIKeyAuth::construct(AuthInput::Dict(BTreeMap::new())).unwrap())
    }
}

#[rstest]
#[case::accepted(None)]
#[case::denied(Some(ProxyException {
    message: "invalid key".to_owned(),
    error_type: "auth_error".to_owned(),
    param: Some("None".to_owned()),
    code: "401".to_owned(),
    openai_code: Some("401".to_owned()),
    headers: BTreeMap::from([("www-authenticate".to_owned(), "Bearer".to_owned())]),
    provider_specific_fields: BTreeMap::new(),
}))]
#[tokio::test]
async fn explicit_key_preserves_auth_result(#[case] refusal: Option<ProxyException>) {
    let adapter = KeyAuthAdapter {
        auth: Arc::new(FakeAuth(refusal.clone())),
    };
    let mut request = sdk_request();
    let result = adapter
        .authenticate("Bearer gateway-key", &mut request)
        .await;
    assert_eq!(result.err(), refusal);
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
        environment: Arc::new(BTreeMap::from([
            ("LANGFUSE_PUBLIC_KEY".to_owned(), "pk-lf-oracle".to_owned()),
            ("LANGFUSE_SECRET_KEY".to_owned(), "true".to_owned()),
            ("DISABLED".to_owned(), "false".to_owned()),
        ])),
    }
}

#[rstest]
#[case::text("LANGFUSE_PUBLIC_KEY", Some("pk-lf-oracle"))]
#[case::python_bool("LANGFUSE_SECRET_KEY", Some("True"))]
#[case::false_value("DISABLED", Some("False"))]
#[case::missing("LANGFUSE_HOST", None)]
#[tokio::test]
async fn secret_adapter_reads_the_value_the_basic_header_prints(
    #[case] name: &str,
    #[case] expected: Option<&str>,
) {
    let found = secret_adapter().get_secret(name).await.unwrap();

    assert_eq!(found.as_ref().map(|value| value.expose_secret()), expected);
}

#[tokio::test]
async fn secret_adapter_keeps_the_lookup_error() {
    let failure = secret_adapter()
        .get_secret("oidc/circleci/langfuse")
        .await
        .unwrap_err();

    assert!(matches!(failure, SecretLookupError::CircleCiTokenMissing));
}

struct Vault(&'static str);

impl ManagerSecretReader for Vault {
    fn read_secret<'borrowed>(
        &'borrowed self,
        secret_name: &'borrowed str,
    ) -> ReaderFuture<'borrowed> {
        Box::pin(async move {
            assert_eq!(secret_name, self.0);
            Some(SecretString::from("pk-managed"))
        })
    }
}

fn install_manager(lookup: &SecretLookup, reader: Arc<dyn ManagerSecretReader>) {
    let manager = ManagerState {
        client: SecretManagerClient::Vault(reader),
        settings: Some(SecretManagerSettings::default()),
        system: Some(KeyManagementSystem::HashicorpVault),
        access_mode: SecretAccessMode::ReadOnly,
        hosted_keys: None,
        writer: None,
    };
    *lookup.manager.write().unwrap() = Some(Arc::new(manager));
}

#[tokio::test]
async fn configured_manager_precedes_the_environment() {
    let adapter = secret_adapter();
    install_manager(&adapter.secrets, Arc::new(Vault("LANGFUSE_PUBLIC_KEY")));
    let value = adapter.get_secret("LANGFUSE_PUBLIC_KEY").await.unwrap();
    assert_eq!(value.unwrap().expose_secret(), "pk-managed");
}

#[rstest]
#[case::bad_port("http://langfuse.example:65536/api", "Port out of range 0-65535")]
#[case::invalid_ipv6("http://[::1/api", "Invalid IPv6 URL")]
#[case::blocked_scheme("ftp://langfuse.example/api", "URL scheme 'ftp' is not allowed")]
#[tokio::test]
async fn url_guard_preserves_validator_errors(#[case] url: &str, #[case] message: &str) {
    let failure = guard("{}", &Verification::Enabled, PUBLIC_ADDRESS)
        .validate_url(url)
        .await
        .unwrap_err();
    assert_eq!(failure.to_string(), message);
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
