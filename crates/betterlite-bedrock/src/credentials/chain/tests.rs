#![cfg(test)]

mod secret_manager;

use std::collections::BTreeMap;
use std::fs::write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_config::tls::Verification;
use betterlite_config::types::ProxyTrust;
use betterlite_core::api::polly::speech::credentials::{CredentialResolver, CredentialSources};
use betterlite_core::api::polly::speech::error::SpeechError;
use betterlite_http::proxy::ProxiedClient;
use betterlite_logging::aws_credentials::{AwsCredentials, AwsCredentialsError, CredentialRequest};
use betterlite_logging::s3_transport::signing::Credentials;
use betterlite_secret_managers::secret_contracts::SecretFuture;
use betterlite_secret_managers::secret_lookup::SecretLookup;
use betterlite_secret_managers::secret_lookup::ports::{
    AzureOidcError, AzureOidcTokens, OidcClock, OidcHttp, OidcHttpError, OidcRequest, OidcResponse,
    OidcTokenCache,
};
use secrecy::{ExposeSecret as _, SecretString};

use super::{AwsCredentialChain, ChainError};
use crate::credentials::CredentialSource;
use crate::credentials::error::CredentialError;

struct NoOidc;

impl OidcHttp for NoOidc {
    fn get(&self, _request: OidcRequest) -> SecretFuture<'_, OidcResponse, OidcHttpError> {
        Box::pin(async move {
            Err(OidcHttpError::Request {
                message: "the credential chain reads no OIDC secrets".to_owned(),
            })
        })
    }
}

impl AzureOidcTokens for NoOidc {
    fn token<'borrowed>(
        &'borrowed self,
        _scope: &'borrowed str,
    ) -> SecretFuture<'borrowed, Option<SecretString>, AzureOidcError> {
        Box::pin(async move { Ok(None) })
    }
}

impl OidcClock for NoOidc {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn unix_seconds(&self) -> i64 {
        0
    }
}

fn client() -> ProxiedClient {
    let policy = ProxyPolicy::resolve(&ProxyTrust::default(), &BTreeMap::new()).unwrap();
    ProxiedClient::outbound(&Arc::new(policy)).unwrap()
}

fn secrets() -> SecretLookup {
    SecretLookup {
        manager: Arc::default(),
        oidc_http: Arc::new(NoOidc),
        azure_tokens: Arc::new(NoOidc),
        clock: Arc::new(NoOidc),
        oidc_cache: OidcTokenCache::default(),
    }
}

// no HOME and no instance metadata, so nothing reads the developer's ~/.aws or the network
fn build(environment: &[(&str, &str)]) -> Result<AwsCredentialChain, ChainError> {
    let mut map: BTreeMap<String, String> = environment
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    map.insert("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned());
    AwsCredentialChain::from_environment(map, &client(), Arc::new(secrets()))
}

fn chain(environment: &[(&str, &str)]) -> AwsCredentialChain {
    build(environment).unwrap()
}

fn settings() -> AwsSettings {
    AwsSettings {
        access_key_id: None,
        secret_access_key: None,
        session_token: None,
        region_name: None,
        session_name: None,
        profile_name: None,
        role_name: None,
        web_identity_token: None,
        sts_endpoint: None,
        external_id: None,
        session_tags: None,
        role_arn: None,
        web_identity_token_file: None,
        bearer_token: None,
    }
}

fn static_settings() -> AwsSettings {
    let mut settings = settings();
    settings.access_key_id = Some(SecretString::from("static"));
    settings.secret_access_key = Some(SecretString::from("secret"));
    settings.region_name = Some("us-west-2".to_owned());
    settings
}

#[test]
fn the_policy_size_comes_from_the_environment() {
    assert_eq!(
        chain(&[("BEDROCK_MAX_POLICY_SIZE", "120")]).max_policy_size,
        120
    );
    assert_eq!(chain(&[]).max_policy_size, 75);
    assert!(matches!(
        build(&[("BEDROCK_MAX_POLICY_SIZE", "large")]),
        Err(ChainError::Section(_))
    ));
}

#[test]
fn the_native_sources_carry_the_platform() {
    let chain = chain(&[("AWS_REGION", "eu-central-1")]);
    assert_eq!(chain.native.timeout, Duration::from_secs(60));
    assert_eq!(
        chain
            .native
            .environment
            .get("AWS_REGION")
            .map(String::as_str),
        Some("eu-central-1")
    );
}

#[test]
fn a_clone_shares_the_credentials_cache() {
    let chain = chain(&[]);
    assert!(Arc::ptr_eq(&chain.cache, &chain.clone().cache));
}

#[test]
fn sts_settings_take_the_endpoint_region() {
    let mut settings = settings();
    settings.sts_endpoint = Some("https://sts.ap-south-1.amazonaws.com".to_owned());
    settings.region_name = Some("us-west-2".to_owned());
    let kwargs = chain(&[])
        .sts_kwargs(&settings, Some("ca-central-1"))
        .unwrap();
    assert_eq!(kwargs.verify, Verification::Enabled);
    assert_eq!(
        kwargs.endpoint_url.as_deref(),
        Some("https://sts.ap-south-1.amazonaws.com")
    );
    assert_eq!(kwargs.region_name.as_deref(), Some("ap-south-1"));
}

#[test]
fn sts_settings_fall_back_to_the_environment() {
    let mut settings = settings();
    settings.region_name = Some("us-west-2".to_owned());
    let region = chain(&[
        ("AWS_REGION", "eu-central-1"),
        ("AWS_DEFAULT_REGION", "us-east-2"),
    ]);
    let kwargs = region.sts_kwargs(&settings, Some("ca-central-1")).unwrap();
    assert_eq!(kwargs.region_name.as_deref(), Some("eu-central-1"));
    let default_region = chain(&[("AWS_DEFAULT_REGION", "us-east-2")]);
    let default_kwargs = default_region
        .sts_kwargs(&settings, Some("ca-central-1"))
        .unwrap();
    assert_eq!(default_kwargs.region_name.as_deref(), Some("us-east-2"));
}

#[test]
fn sts_settings_take_the_call_region_last() {
    let mut settings = settings();
    settings.region_name = Some("us-west-2".to_owned());
    let chain = chain(&[]);
    let kwargs = chain.sts_kwargs(&settings, Some("ca-central-1")).unwrap();
    assert_eq!(kwargs.region_name.as_deref(), Some("ca-central-1"));
    let settings_kwargs = chain.sts_kwargs(&settings, None).unwrap();
    assert_eq!(settings_kwargs.region_name.as_deref(), Some("us-west-2"));
    assert_eq!(settings_kwargs.endpoint_url, None);
}

// LiteLLM's get_credentials fills a None region from AWS_REGION_NAME, so both entry points resolve the static keys from the environment region
#[tokio::test]
async fn aws_region_name_reaches_both_entry_points() {
    let chain = chain(&[("AWS_REGION_NAME", "eu-north-1")]);
    let kwargs = chain.sts_kwargs(&settings(), None).unwrap();
    assert!(kwargs.region_name.is_none());
    let mut keys = settings();
    keys.access_key_id = Some(SecretString::from("static"));
    keys.secret_access_key = Some(SecretString::from("secret"));
    let direct = chain.get_credentials(&keys, None).await.unwrap();
    assert_eq!(direct.access_key_id.expose_secret(), "static");
    let resolved = chain.resolve_with_region(&keys, None).await.unwrap();
    assert_eq!(resolved.access_key_id.expose_secret(), "static");
}

// LiteLLM fills aws_sts_endpoint from AWS_STS_ENDPOINT before it builds the STS client, so get_credentials rejects the environment's malformed endpoint
#[tokio::test]
async fn the_environment_sts_endpoint_reaches_the_sts_client() {
    let chain = chain(&[("AWS_STS_ENDPOINT", "https://[::1")]);
    let mut settings = settings();
    settings.access_key_id = Some(SecretString::from("static"));
    settings.secret_access_key = Some(SecretString::from("secret"));
    settings.region_name = Some("us-west-2".to_owned());
    assert!(matches!(
        chain.get_credentials(&settings, None).await,
        Err(CredentialError::StsEndpoint(_))
    ));
}

#[test]
fn an_invalid_sts_endpoint_is_a_typed_error() {
    let mut settings = settings();
    settings.sts_endpoint = Some("https://[::1".to_owned());
    assert!(matches!(
        chain(&[]).sts_kwargs(&settings, None),
        Err(CredentialError::StsEndpoint(_))
    ));
}

#[tokio::test]
async fn static_keys_come_back_with_the_session_token() {
    let mut settings = settings();
    settings.access_key_id = Some(SecretString::from("static"));
    settings.secret_access_key = Some(SecretString::from("secret"));
    settings.session_token = Some(SecretString::from("session"));
    let credentials = chain(&[]).get_credentials(&settings, None).await.unwrap();
    assert_eq!(credentials.access_key_id.expose_secret(), "static");
    assert_eq!(credentials.secret_access_key.expose_secret(), "secret");
    let token = credentials
        .session_token
        .as_ref()
        .expect("the session token comes back");
    assert_eq!(token.expose_secret(), "session");
}

#[tokio::test]
async fn environment_keys_resolve_when_the_settings_have_none() {
    let chain = chain(&[
        ("AWS_ACCESS_KEY_ID", "env-access"),
        ("AWS_SECRET_ACCESS_KEY", "env-secret"),
        ("AWS_SESSION_TOKEN", "env-token"),
    ]);
    let credentials = chain.get_credentials(&settings(), None).await.unwrap();
    assert_eq!(credentials.access_key_id.expose_secret(), "env-access");
    assert_eq!(credentials.secret_access_key.expose_secret(), "env-secret");
    let token = credentials
        .session_token
        .as_ref()
        .expect("the environment session token comes back");
    assert_eq!(token.expose_secret(), "env-token");
}

#[tokio::test]
async fn a_profile_reads_the_credentials_file() {
    let directory = tempfile::tempdir().unwrap();
    let credentials_file = directory.path().join("credentials");
    write(
        &credentials_file,
        "[fixture]\naws_access_key_id = profile-access\naws_secret_access_key = profile-secret\n",
    )
    .unwrap();
    let config_file = directory.path().join("config");
    write(&config_file, "[profile fixture]\nregion = us-west-2\n").unwrap();
    let chain = chain(&[
        (
            "AWS_SHARED_CREDENTIALS_FILE",
            credentials_file.to_str().unwrap(),
        ),
        ("AWS_CONFIG_FILE", config_file.to_str().unwrap()),
        ("AWS_ACCESS_KEY_ID", "env-access"),
        ("AWS_SECRET_ACCESS_KEY", "env-secret"),
    ]);
    let mut settings = settings();
    settings.profile_name = Some("fixture".to_owned());
    let credentials = chain.get_credentials(&settings, None).await.unwrap();
    assert_eq!(credentials.access_key_id.expose_secret(), "profile-access");
    assert_eq!(
        credentials.secret_access_key.expose_secret(),
        "profile-secret"
    );
}

// resolve_with_region puts the call's region in place of the settings' aws_region_name, as LiteLLM does
#[tokio::test]
async fn the_call_region_makes_static_keys_resolve() {
    let mut settings = settings();
    settings.access_key_id = Some(SecretString::from("static"));
    settings.secret_access_key = Some(SecretString::from("secret"));
    let chain = chain(&[]);
    chain.get_credentials(&settings, None).await.unwrap_err();
    let credentials = CredentialSource::resolve(&chain, settings, "eu-west-1".to_owned())
        .await
        .unwrap();
    assert_eq!(credentials.access_key_id.expose_secret(), "static");
}

#[tokio::test]
async fn credential_source_answers_the_static_keys() {
    let credentials =
        CredentialSource::resolve(&chain(&[]), static_settings(), "eu-west-1".to_owned())
            .await
            .unwrap();
    assert_eq!(credentials.access_key_id.expose_secret(), "static");
    assert_eq!(credentials.secret_access_key.expose_secret(), "secret");
}

#[tokio::test]
async fn polly_resolver_answers_the_static_keys() {
    let sources = CredentialSources {
        aws_access_key_id: Some("static"),
        aws_secret_access_key: Some("secret"),
        aws_session_token: None,
        aws_region_name: Some("us-east-1"),
        aws_session_name: None,
        aws_profile_name: None,
        aws_role_name: None,
        aws_web_identity_token: None,
        aws_sts_endpoint: None,
        aws_external_id: None,
    };
    let credentials = CredentialResolver::resolve(&chain(&[]), &sources)
        .await
        .unwrap();
    assert_eq!(credentials.access_key_id.expose_secret(), "static");
    assert_eq!(credentials.secret_access_key.expose_secret(), "secret");
}

#[tokio::test]
async fn polly_resolver_reports_the_chain_error() {
    let sources = CredentialSources {
        aws_access_key_id: Some("static"),
        aws_secret_access_key: Some("secret"),
        aws_session_token: None,
        aws_region_name: Some("us-east-1"),
        aws_session_name: None,
        aws_profile_name: None,
        aws_role_name: None,
        aws_web_identity_token: None,
        aws_sts_endpoint: Some("https://[::1"),
        aws_external_id: None,
    };
    let result = CredentialResolver::resolve(&chain(&[]), &sources).await;
    assert!(matches!(result, Err(SpeechError::Credentials { .. })));
}

// B10194's port: GetCredentials answers from the settings, DefaultChain from its keys or the SDK chain
#[tokio::test]
async fn logging_requests_resolve_through_the_chain() {
    let resolver = chain(&[
        ("AWS_ACCESS_KEY_ID", "env-access"),
        ("AWS_SECRET_ACCESS_KEY", "env-secret"),
        ("AWS_SESSION_TOKEN", "env-token"),
    ]);
    let from_settings = AwsCredentials::resolve(
        &resolver,
        &CredentialRequest::GetCredentials(Box::new(static_settings())),
    )
    .await
    .unwrap();
    assert_eq!(from_settings.access_key_id.expose_secret(), "static");
    assert_eq!(from_settings.secret_access_key.expose_secret(), "secret");
    let keys = Credentials {
        access_key_id: SecretString::from("chain-access"),
        secret_access_key: SecretString::from("chain-secret"),
        session_token: Some(SecretString::from("chain-token")),
    };
    let answered = AwsCredentials::resolve(
        &resolver,
        &CredentialRequest::DefaultChain {
            keys: Some(keys),
            region: Some("eu-west-1".to_owned()),
        },
    )
    .await
    .unwrap();
    assert_eq!(answered.access_key_id.expose_secret(), "chain-access");
    assert_eq!(answered.secret_access_key.expose_secret(), "chain-secret");
    assert_eq!(
        answered
            .session_token
            .expect("the request keys carry their token")
            .expose_secret(),
        "chain-token"
    );
}

#[tokio::test]
async fn default_chain_without_keys_reads_the_environment() {
    let resolver = chain(&[
        ("AWS_ACCESS_KEY_ID", "env-access"),
        ("AWS_SECRET_ACCESS_KEY", "env-secret"),
        ("AWS_SESSION_TOKEN", "env-token"),
    ]);
    let without_keys = CredentialRequest::DefaultChain {
        keys: None,
        region: Some("eu-west-1".to_owned()),
    };
    let from_environment = AwsCredentials::resolve(&resolver, &without_keys)
        .await
        .unwrap();
    assert_eq!(from_environment.access_key_id.expose_secret(), "env-access");
    assert_eq!(
        from_environment.secret_access_key.expose_secret(),
        "env-secret"
    );
    assert_eq!(
        from_environment
            .session_token
            .expect("the environment token comes back")
            .expose_secret(),
        "env-token"
    );
    let empty = AwsCredentials::resolve(&chain(&[]), &without_keys).await;
    assert!(matches!(empty, Err(AwsCredentialsError::Unresolved(_))));
}
