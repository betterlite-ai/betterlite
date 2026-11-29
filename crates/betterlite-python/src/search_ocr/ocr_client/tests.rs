#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_config::proxy::ProxyPolicy;
use betterlite_config::tls::TlsPolicy;
use betterlite_config::types::ProxyTrust;
use betterlite_http::proxy::limits::TransportLimits;
use betterlite_http::proxy::pool::ClientPool;
use betterlite_ocr::json::{Json, Object};
use betterlite_ocr::ocr_auth::{AwsRequestSigner, AwsSigningRequest};
use betterlite_ocr::ocr_config::Secrets;
use betterlite_ocr::ocr_error::{OcrAuthError, OcrError};
use betterlite_ocr::ocr_http::{OcrClient, SecretSource as _};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::{ExposeSecret, SecretString};

use super::{EnvironmentSecrets, aws_settings, build, host_supplied_credentials};
use crate::completion::setup::runtime_config;

const ACCESS_KEY: &str = "AKIDEXAMPLE";
const SECRET_KEY: &str = "secret";

#[test]
fn secret_reads_a_named_environment_value() {
    let environment = BTreeMap::from([(String::from("MISTRAL_API_KEY"), String::from("sk-test"))]);
    let source = EnvironmentSecrets { environment };
    let secret = source
        .secret("MISTRAL_API_KEY")
        .expect("the lookup answers")
        .expect("the name is set");
    assert_eq!(secret.expose_secret(), "sk-test");
}

#[test]
fn secret_reads_an_empty_value_as_unset() {
    let environment = BTreeMap::from([(String::from("MISTRAL_API_KEY"), String::new())]);
    let source = EnvironmentSecrets { environment };
    let empty = source
        .secret("MISTRAL_API_KEY")
        .expect("the lookup answers");
    assert!(empty.is_none());
    let absent = source
        .secret("AWS_ACCESS_KEY_ID")
        .expect("the lookup answers");
    assert!(absent.is_none());
}

fn environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("AWS_ACCESS_KEY_ID".to_owned(), ACCESS_KEY.to_owned()),
        ("AWS_SECRET_ACCESS_KEY".to_owned(), SECRET_KEY.to_owned()),
        ("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned()),
    ])
}

// no key anywhere, and the SDK chain reads no profile file from the host running the test
fn missing_environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("AWS_EC2_METADATA_DISABLED".to_owned(), "true".to_owned()),
        (
            "AWS_CONFIG_FILE".to_owned(),
            "/nonexistent/b10203-config".to_owned(),
        ),
        (
            "AWS_SHARED_CREDENTIALS_FILE".to_owned(),
            "/nonexistent/b10203-credentials".to_owned(),
        ),
    ])
}

fn chain(environment: &BTreeMap<String, String>) -> AwsCredentialChain {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), environment).unwrap());
    let tls = TlsPolicy::resolve(&runtime_config(), environment, None).unwrap();
    let pool = ClientPool::new(1, TransportLimits::DEFAULT);
    let client = pool.client(&tls, &policy).unwrap();
    AwsCredentialChain::from_environment(
        environment.clone(),
        &client,
        Arc::new(SecretLookup::environment_only()),
    )
    .unwrap()
}

fn ocr_client(environment: &BTreeMap<String, String>, aws: &AwsCredentialChain) -> OcrClient {
    let policy = Arc::new(ProxyPolicy::resolve(&ProxyTrust::default(), environment).unwrap());
    let tls = TlsPolicy::resolve(&runtime_config(), environment, None).unwrap();
    let pool = ClientPool::new(1, TransportLimits::DEFAULT);
    build(&pool, &tls, &policy, environment, aws).unwrap()
}

fn header<'headers>(headers: &'headers [(String, String)], name: &str) -> &'headers str {
    headers
        .iter()
        .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
        .expect("the signed request carries the header")
}

async fn sign_with(
    signer: &dyn AwsRequestSigner,
    params: &Object,
    headers: &[(String, String)],
) -> Result<Vec<(String, String)>, OcrError> {
    signer
        .sign(&AwsSigningRequest {
            method: "POST",
            url: "https://textract.us-east-1.amazonaws.com/",
            headers,
            body: b"{}",
            service: "textract",
            region: "us-east-1",
            optional_params: params,
            secrets: &Secrets::new(),
        })
        .await
}

fn keys(access_key_id: &str, secret_access_key: &str) -> Object {
    Object::from([
        (
            "aws_access_key_id".to_owned(),
            Json::Text(access_key_id.to_owned()),
        ),
        (
            "aws_secret_access_key".to_owned(),
            Json::Text(secret_access_key.to_owned()),
        ),
        (
            "aws_session_token".to_owned(),
            Json::Text("session-token".to_owned()),
        ),
    ])
}

fn text(name: &str, value: &str) -> (String, Json) {
    (name.to_owned(), Json::Text(value.to_owned()))
}

fn exposed(value: Option<&SecretString>) -> Option<&str> {
    value.map(ExposeSecret::expose_secret)
}

#[test]
fn every_aws_param_reaches_the_settings() {
    let params = Object::from([
        text("aws_access_key_id", "AKID"),
        text("aws_secret_access_key", "secret"),
        text("aws_session_token", "token"),
        text("aws_region_name", "us-east-2"),
        text("aws_session_name", "session"),
        text("aws_profile_name", "profile"),
        text("aws_role_name", "role"),
        text("aws_web_identity_token", "identity"),
        text("aws_sts_endpoint", "https://sts.example.com"),
        text("aws_external_id", "external"),
    ]);
    let settings = aws_settings(&params).expect("the params map");

    assert_eq!(exposed(settings.access_key_id.as_ref()), Some("AKID"));
    assert_eq!(exposed(settings.secret_access_key.as_ref()), Some("secret"));
    assert_eq!(exposed(settings.session_token.as_ref()), Some("token"));
    assert_eq!(
        exposed(settings.web_identity_token.as_ref()),
        Some("identity")
    );
    assert_eq!(settings.region_name.as_deref(), Some("us-east-2"));
    assert_eq!(settings.session_name.as_deref(), Some("session"));
    assert_eq!(settings.profile_name.as_deref(), Some("profile"));
    assert_eq!(settings.role_name.as_deref(), Some("role"));
    assert_eq!(
        settings.sts_endpoint.as_deref(),
        Some("https://sts.example.com")
    );
    assert_eq!(settings.external_id.as_deref(), Some("external"));
}

async fn sign_from_environment(params: &Object) -> Vec<(String, String)> {
    let environment = environment();
    let aws = chain(&environment);
    let client = ocr_client(&environment, &aws);
    let headers = [(
        "Content-Type".to_owned(),
        "application/x-amz-json-1.1".to_owned(),
    )];
    let signer: &dyn AwsRequestSigner = client.aws.as_ref();
    sign_with(signer, params, &headers)
        .await
        .expect("the request signs")
}

#[tokio::test]
async fn textract_requests_sign_with_the_chain() {
    let unsigned = sign_from_environment(&Object::new()).await;
    let chain_authorization = header(&unsigned, "Authorization");
    assert!(
        chain_authorization.starts_with(&format!("AWS4-HMAC-SHA256 Credential={ACCESS_KEY}/")),
        "{chain_authorization}"
    );
    assert!(
        chain_authorization.contains("/us-east-1/textract/aws4_request"),
        "{chain_authorization}"
    );
    assert!(!header(&unsigned, "X-Amz-Date").is_empty());

    let params_signed = sign_from_environment(&keys("AKIDPARAMS", SECRET_KEY)).await;
    let params_authorization = header(&params_signed, "Authorization");
    assert!(
        params_authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIDPARAMS/"),
        "{params_authorization}"
    );
}

#[tokio::test]
async fn textract_requests_carry_a_host_supplied_session_token() {
    let signed = sign_from_environment(&keys("AKIDPARAMS", SECRET_KEY)).await;
    assert_eq!(header(&signed, "X-Amz-Security-Token"), "session-token");
}

#[tokio::test]
async fn textract_requests_trim_a_host_supplied_pair() {
    let signed = sign_from_environment(&keys("  AKIDPADDED  ", SECRET_KEY)).await;
    let authorization = header(&signed, "Authorization");
    assert!(
        authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIDPADDED/"),
        "{authorization}"
    );
}

#[tokio::test]
async fn textract_requests_read_an_empty_host_supplied_pair_as_unset() {
    // with a session token the blank pair signs as given;
    // without one it falls through to the chain
    let empty = Object::from([
        text("aws_access_key_id", ""),
        text("aws_secret_access_key", ""),
    ]);
    let signed = sign_from_environment(&empty).await;
    let authorization = header(&signed, "Authorization");
    assert!(
        authorization.starts_with(&format!("AWS4-HMAC-SHA256 Credential={ACCESS_KEY}/")),
        "{authorization}"
    );
}

#[test]
fn a_single_host_supplied_key_is_not_a_pair() {
    let access_only = Object::from([text("aws_access_key_id", "AKIDPARAMS")]);
    let secret_only = Object::from([text("aws_secret_access_key", "secretparams")]);
    let access_settings = aws_settings(&access_only).expect("the params map");
    let secret_settings = aws_settings(&secret_only).expect("the params map");

    assert!(host_supplied_credentials(&access_settings).is_none());
    assert!(host_supplied_credentials(&secret_settings).is_none());
}

#[tokio::test]
async fn a_single_host_supplied_key_falls_back_to_the_chain() {
    let without_secret = Object::from([
        text("aws_access_key_id", "AKIDPARAMS"),
        text("aws_session_token", "session-token"),
    ]);
    let without_secret_signed = sign_from_environment(&without_secret).await;
    let params_authorization = header(&without_secret_signed, "Authorization");
    assert!(
        params_authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIDPARAMS/"),
        "{params_authorization}"
    );

    let without_access = Object::from([
        text("aws_secret_access_key", "secretparams"),
        text("aws_session_token", "session-token"),
    ]);
    let without_access_signed = sign_from_environment(&without_access).await;
    let env_authorization = header(&without_access_signed, "Authorization");
    assert!(
        env_authorization.starts_with(&format!("AWS4-HMAC-SHA256 Credential={ACCESS_KEY}/")),
        "{env_authorization}"
    );
}

#[tokio::test]
async fn a_missing_credential_is_an_auth_error() {
    let environment = missing_environment();
    let aws = chain(&environment);
    let client = ocr_client(&environment, &aws);
    let signer: &dyn AwsRequestSigner = client.aws.as_ref();

    let error = sign_with(signer, &Object::new(), &[])
        .await
        .expect_err("no credential resolves");

    assert!(
        matches!(
            &error,
            OcrError::Auth(OcrAuthError::InvalidConfiguration { .. })
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_header_that_cannot_be_signed_is_an_auth_error() {
    let environment = environment();
    let aws = chain(&environment);
    let client = ocr_client(&environment, &aws);
    let signer: &dyn AwsRequestSigner = client.aws.as_ref();
    let headers = [("x-test".to_owned(), "line\nbreak".to_owned())];

    let error = sign_with(signer, &Object::new(), &headers)
        .await
        .expect_err("the header cannot be signed");

    assert!(
        matches!(
            &error,
            OcrError::Auth(OcrAuthError::InvalidConfiguration { .. })
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_non_text_param_is_a_request_field_error() {
    let environment = environment();
    let aws = chain(&environment);
    let client = ocr_client(&environment, &aws);
    let signer: &dyn AwsRequestSigner = client.aws.as_ref();
    let params = Object::from([("aws_region_name".to_owned(), Json::Bool(true))]);

    let error = sign_with(signer, &params, &[])
        .await
        .expect_err("the param is not text");

    assert!(
        matches!(&error, OcrError::RequestField { path } if path == "aws_region_name"),
        "{error:?}"
    );
}
