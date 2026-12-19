use std::collections::BTreeMap;
use std::io;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use aws_credential_types::provider::ProvideCredentials as _;
use aws_smithy_async::rt::sleep::{SharedAsyncSleep, TokioSleep};
use aws_smithy_async::time::{SharedTimeSource, StaticTimeSource};
use aws_smithy_runtime_api::client::http::{
    HttpConnector, HttpConnectorFuture, SharedHttpConnector, http_client_fn,
};
use aws_smithy_runtime_api::client::orchestrator::{HttpRequest, HttpResponse};
use aws_smithy_runtime_api::client::result::ConnectorError;
use aws_smithy_runtime_api::http::StatusCode;
use aws_smithy_types::body::SdkBody;
use aws_types::os_shim_internal::Fs;
use betterlite_http::aws_sources::NativeSources;
use betterlite_secret_managers::aws::client_init::AwsKeyManagementSettings;
use betterlite_secret_managers::aws::request_signing::{
    AwsCredentialsInfo, AwsOptionalParams, CredentialResolver,
};
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use url::form_urlencoded;

use super::chain;
use crate::credentials::chain::AwsCredentialChain;
use crate::credentials::chain::secret_manager::SdkDefaultChain;
use crate::credentials::chain::secret_manager::secret_manager_client;

const NOW: u64 = 1_767_225_600;
const RUNTIME_ENDPOINT: &str = "https://bedrock-runtime.eu-west-1.amazonaws.com";
const CALLER_IDENTITY: &str = "<GetCallerIdentityResponse><GetCallerIdentityResult><Arn>arn:aws:iam::123456789012:user/caller</Arn><UserId>fixture</UserId><Account>123456789012</Account></GetCallerIdentityResult></GetCallerIdentityResponse>";
const ASSUMED_ROLE: &str = "<AssumeRoleResponse><AssumeRoleResult><Credentials><AccessKeyId>role-access</AccessKeyId><SecretAccessKey>role-secret</SecretAccessKey><SessionToken>role-token</SessionToken><Expiration>2026-01-01T01:00:00Z</Expiration></Credentials></AssumeRoleResult></AssumeRoleResponse>";

fn filled_params(explicit_region: Option<&str>) -> AwsOptionalParams {
    AwsOptionalParams {
        aws_role_name: None,
        aws_session_name: Some("session".to_owned()),
        aws_region_name: explicit_region.map(str::to_owned),
        aws_external_id: Some("external".to_owned()),
        aws_profile_name: None,
        aws_web_identity_token: Some(SecretString::from("web-token")),
        aws_sts_endpoint: Some("https://sts.example.test".to_owned()),
        aws_access_key_id: Some(SecretString::from("static")),
        aws_secret_access_key: Some(SecretString::from("secret")),
        aws_session_token: Some(SecretString::from("session-token")),
        aws_bedrock_runtime_endpoint: Some(RUNTIME_ENDPOINT.to_owned()),
    }
}

fn assert_drained(params: &AwsOptionalParams) {
    assert!(params.aws_role_name.is_none());
    assert!(params.aws_session_name.is_none());
    assert!(params.aws_region_name.is_none());
    assert!(params.aws_external_id.is_none());
    assert!(params.aws_profile_name.is_none());
    assert!(params.aws_web_identity_token.is_none());
    assert!(params.aws_sts_endpoint.is_none());
    assert!(params.aws_access_key_id.is_none());
    assert!(params.aws_secret_access_key.is_none());
    assert!(params.aws_session_token.is_none());
    assert!(params.aws_bedrock_runtime_endpoint.is_none());
}

#[derive(Debug, Clone)]
struct RecordedCall {
    action: String,
    url: String,
    form: BTreeMap<String, String>,
}

#[derive(Debug, Default)]
struct RecordedCalls(Mutex<Vec<RecordedCall>>);

impl RecordedCalls {
    fn calls(&self) -> Vec<RecordedCall> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[derive(Debug, Clone)]
struct FakeSts {
    calls: Arc<RecordedCalls>,
}

fn refused(message: &'static str) -> HttpConnectorFuture {
    HttpConnectorFuture::ready(Err(ConnectorError::other(
        Box::new(io::Error::other(message)),
        None,
    )))
}

impl HttpConnector for FakeSts {
    fn call(&self, request: HttpRequest) -> HttpConnectorFuture {
        let body = request.body().bytes().unwrap_or_default();
        let form: BTreeMap<String, String> = form_urlencoded::parse(body)
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect();
        let action = form.get("Action").cloned().unwrap_or_default();
        self.calls
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(RecordedCall {
                action: action.clone(),
                url: request.uri().to_owned(),
                form,
            });
        let reply = match action.as_str() {
            "GetCallerIdentity" => CALLER_IDENTITY,
            "AssumeRole" => ASSUMED_ROLE,
            _ => return refused("the fixture has no answer for this action"),
        };
        let Ok(status) = StatusCode::try_from(200_u16) else {
            return refused("the fixture status is invalid");
        };
        HttpConnectorFuture::ready(Ok(HttpResponse::new(
            status,
            SdkBody::from(reply.to_owned()),
        )))
    }
}

// The chain fixture above, but its STS and SDK calls reach the fake connector instead of the network
fn sts_chain(environment: &[(&str, &str)]) -> (AwsCredentialChain, Arc<RecordedCalls>) {
    let base = chain(environment);
    let calls = Arc::new(RecordedCalls::default());
    let connector = FakeSts {
        calls: Arc::clone(&calls),
    };
    let native = NativeSources {
        environment: base.native.environment.clone(),
        filesystem: Fs::from_slice(&[]),
        client: http_client_fn(move |_, _| SharedHttpConnector::new(connector.clone())),
        clock: SharedTimeSource::new(StaticTimeSource::new(
            UNIX_EPOCH.checked_add(Duration::from_secs(NOW)).unwrap(),
        )),
        sleep: SharedAsyncSleep::new(TokioSleep::new()),
        timeout: Duration::from_secs(5),
    };
    let chain = AwsCredentialChain {
        cache: base.cache,
        native: Arc::new(native),
        secrets: base.secrets,
        max_policy_size: base.max_policy_size,
    };
    (chain, calls)
}

#[rstest]
#[case::explicit(Some("ap-south-1"), &[], "ap-south-1")]
#[case::environment_region_name(None, &[("AWS_REGION_NAME", "eu-north-1")], "eu-north-1")]
#[case::environment_region(None, &[("AWS_REGION", "eu-central-1")], "eu-central-1")]
#[case::session_region(None, &[("AWS_DEFAULT_REGION", "us-east-2")], "us-east-2")]
#[case::fallback(None, &[], "us-west-2")]
#[tokio::test]
async fn secret_manager_params_resolve_through_the_chain(
    #[case] explicit_region: Option<&str>,
    #[case] environment: &[(&str, &str)],
    #[case] expected_region: &str,
) {
    let chain = chain(environment);
    let mut params = filled_params(explicit_region);
    let info = CredentialResolver::resolve_credentials(&chain, &mut params)
        .await
        .unwrap();
    assert_eq!(info.aws_region_name, expected_region);
    assert_eq!(
        info.aws_bedrock_runtime_endpoint.as_deref(),
        Some(RUNTIME_ENDPOINT)
    );
    assert_eq!(info.credentials.access_key_id.expose_secret(), "static");
    assert_eq!(info.credentials.secret_access_key.expose_secret(), "secret");
    assert_eq!(
        info.credentials
            .session_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("session-token")
    );
    assert_drained(&params);
}

fn role_params() -> AwsOptionalParams {
    AwsOptionalParams {
        aws_role_name: Some("arn:aws:iam::123456789012:role/Reader".to_owned()),
        aws_session_name: Some("session".to_owned()),
        aws_region_name: None,
        aws_external_id: Some("external".to_owned()),
        aws_profile_name: None,
        aws_web_identity_token: None,
        aws_sts_endpoint: Some("https://sts.example.test".to_owned()),
        aws_access_key_id: Some(SecretString::from("static")),
        aws_secret_access_key: Some(SecretString::from("secret")),
        aws_session_token: None,
        aws_bedrock_runtime_endpoint: None,
    }
}

fn assert_role_credentials(info: &AwsCredentialsInfo) {
    assert_eq!(
        info.credentials.access_key_id.expose_secret(),
        "role-access"
    );
    assert_eq!(
        info.credentials.secret_access_key.expose_secret(),
        "role-secret"
    );
    assert_eq!(
        info.credentials
            .session_token
            .as_ref()
            .map(ExposeSecret::expose_secret),
        Some("role-token")
    );
}

#[tokio::test]
async fn a_role_name_assumes_it_through_the_chain() {
    let (chain, calls) = sts_chain(&[
        ("AWS_ACCESS_KEY_ID", "caller-access"),
        ("AWS_SECRET_ACCESS_KEY", "caller-secret"),
    ]);
    let mut params = role_params();
    let info = CredentialResolver::resolve_credentials(&chain, &mut params)
        .await
        .unwrap();
    assert_role_credentials(&info);
    let recorded = calls.calls();
    let actions = recorded
        .iter()
        .map(|call| call.action.as_str())
        .collect::<Vec<_>>();
    assert_eq!(actions, ["GetCallerIdentity", "AssumeRole"]);
    let assume = recorded
        .iter()
        .find(|call| call.action == "AssumeRole")
        .unwrap();
    assert_eq!(
        assume.form.get("RoleSessionName").map(String::as_str),
        Some("session")
    );
    assert_eq!(
        assume.form.get("ExternalId").map(String::as_str),
        Some("external")
    );
    assert!(
        assume.url.starts_with("https://sts.example.test"),
        "the STS endpoint setting routes the AssumeRole call"
    );
}

// The boot slot keeps the client load_aws_secret_manager hands it, so secret_manager_client answers the manager instead of reporting it missing
#[test]
fn secret_manager_client_lands_in_the_slot() {
    let environment = BTreeMap::from([
        ("AWS_REGION_NAME".to_owned(), "eu-west-1".to_owned()),
        ("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned()),
    ]);
    let settings = AwsKeyManagementSettings {
        aws_region_name: Some("eu-west-1".to_owned()),
        aws_role_name: None,
        aws_session_name: None,
        aws_external_id: None,
        aws_profile_name: None,
        aws_web_identity_token: None,
        aws_sts_endpoint: None,
        replica_regions: Vec::new(),
        kms_key_id: None,
    };
    let client = secret_manager_client(&environment, &settings).unwrap();
    assert_eq!(client.aws_region_name.as_deref(), Some("eu-west-1"));
    assert_eq!(
        client
            .dependencies
            .environment
            .get("AWS_REGION_NAME")
            .map(String::as_str),
        Some("eu-west-1")
    );
}

#[tokio::test]
async fn kms_credentials_use_the_sdk_default_chain() {
    let chain = chain(&[
        ("AWS_ACCESS_KEY_ID", "env-access"),
        ("AWS_SECRET_ACCESS_KEY", "env-secret"),
        ("AWS_ROLE_NAME", "arn:aws:iam::123456789012:role/ignored"),
        ("AWS_REGION_NAME", "ap-southeast-2"),
    ]);
    let credentials = chain.kms_credentials().provide_credentials().await.unwrap();
    assert_eq!(credentials.access_key_id(), "env-access");
    assert_eq!(credentials.secret_access_key(), "env-secret");
    assert!(credentials.session_token().is_none());
}

// The provider holds the SDK sources, so its debug output names the region and none of them
#[test]
fn the_sdk_default_chain_debug_names_only_the_region() {
    let chain = chain(&[("AWS_ACCESS_KEY_ID", "env-access")]);
    let provider = SdkDefaultChain {
        native: Arc::clone(&chain.native),
        region: Some("eu-west-1".to_owned()),
    };
    let text = format!("{provider:?}");
    assert!(text.starts_with("SdkDefaultChain {"));
    assert!(text.contains("region: Some(\"eu-west-1\")"));
}
