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
use betterlite_ocr::ocr_http::{OcrClient, SecretSource as _};
use betterlite_secret_managers::secret_lookup::SecretLookup;
use secrecy::ExposeSecret as _;

use super::{EnvironmentSecrets, build};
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

#[tokio::test]
async fn textract_requests_sign_with_the_chain() {
    let environment = environment();
    let aws = chain(&environment);
    let client = ocr_client(&environment, &aws);
    let headers = [(
        "Content-Type".to_owned(),
        "application/x-amz-json-1.1".to_owned(),
    )];
    let no_params = Object::new();
    let signer: &dyn AwsRequestSigner = client.aws.as_ref();

    let signed = signer
        .sign(&AwsSigningRequest {
            method: "POST",
            url: "https://textract.us-east-1.amazonaws.com/",
            headers: &headers,
            body: b"{}",
            service: "textract",
            region: "us-east-1",
            optional_params: &no_params,
            secrets: &Secrets::new(),
        })
        .await
        .expect("the request signs");

    let authorization = header(&signed, "Authorization");
    assert!(
        authorization.starts_with(&format!("AWS4-HMAC-SHA256 Credential={ACCESS_KEY}/")),
        "{authorization}"
    );
    assert!(
        authorization.contains("/us-east-1/textract/aws4_request"),
        "{authorization}"
    );
    assert!(!header(&signed, "X-Amz-Date").is_empty());

    let params = Object::from([
        (
            "aws_access_key_id".to_owned(),
            Json::Text("AKIDPARAMS".to_owned()),
        ),
        (
            "aws_secret_access_key".to_owned(),
            Json::Text(SECRET_KEY.to_owned()),
        ),
    ]);
    let signed = signer
        .sign(&AwsSigningRequest {
            method: "POST",
            url: "https://textract.us-east-1.amazonaws.com/",
            headers: &headers,
            body: b"{}",
            service: "textract",
            region: "us-east-1",
            optional_params: &params,
            secrets: &Secrets::new(),
        })
        .await
        .expect("the request signs");

    let authorization = header(&signed, "Authorization");
    assert!(
        authorization.starts_with("AWS4-HMAC-SHA256 Credential=AKIDPARAMS/"),
        "{authorization}"
    );
}
