#![cfg(test)]

use std::collections::BTreeMap;
use std::future::ready;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_context::local_ttl_cache::{
    LocalTtlCache,
    dual::{Diagnostics, DualLocalCache},
};
use betterlite_redact::secret::Redactor;
use indexmap::IndexMap;
use secrecy::SecretString;

use crate::aws_settings::credential_cache::{CredentialCache, Parameter};
use crate::aws_settings::sources::{Credentials, ResolvedCredentials};
use crate::bedrock_settings::ErrorHeaders;
use crate::credentials::{CredentialSource, error::CredentialError};
use crate::invoke_primitives::signing::SignRequest;
use crate::openai_invoke::auth::{AuthError, AwsSigner, sign_request};
use crate::openai_invoke::{Surface, error_class};
use crate::signing::request::AwsSignedRequest;
use crate::signing::target::RegionInputs;

struct Source {
    cache: CredentialCache,
    calls: AtomicUsize,
}

impl CredentialSource for Source {
    async fn resolve(
        &self,
        settings: AwsSettings,
        region: String,
    ) -> Result<Credentials, CredentialError> {
        assert_eq!(region, "eu-west-1");
        let access = settings
            .access_key_id
            .ok_or(CredentialError::MissingCredentials)?;
        let secret = settings
            .secret_access_key
            .ok_or(CredentialError::MissingCredentials)?;
        let parameters = BTreeMap::from([
            ("access".to_owned(), Parameter::Text(access.clone())),
            ("secret".to_owned(), Parameter::Text(secret.clone())),
        ]);
        Ok(self
            .cache
            .get_or_fetch(&parameters, || async {
                self.calls.fetch_add(1, Ordering::SeqCst);
                Ok(ResolvedCredentials {
                    credentials: Credentials {
                        access_key_id: access,
                        secret_access_key: secret,
                        session_token: settings.session_token,
                    },
                    cache_ttl: None,
                })
            })
            .await?)
    }
}

fn signer() -> AwsSigner<Source> {
    let memory =
        LocalTtlCache::with_clock(Some(1000), None, None, 1024, Arc::new(|| 0.0_f64)).unwrap();
    AwsSigner {
        credentials: Source {
            cache: CredentialCache::new(DualLocalCache {
                memory: Arc::new(Mutex::new(memory)),
                default_in_memory_ttl: None,
                scope: None,
                diagnostics: Diagnostics {
                    redactor: Arc::new(Redactor::new(16).unwrap()),
                    emit: Arc::new(|_| {}),
                },
            })
            .unwrap(),
            calls: AtomicUsize::new(0),
        },
    }
}

async fn signed(source: &AwsSigner<Source>, secret: &str) -> AwsSignedRequest {
    let options = serde_json::from_str(&format!(
        r#"{{"aws_access_key_id":"fixture-access","aws_secret_access_key":"{secret}"}}"#
    ))
    .unwrap();
    let output = sign_request(
        Surface::Runtime,
        SignRequest {
            headers: &[],
            optional_params: &options,
            request_data: &IndexMap::new(),
            api_base: "https://bedrock-runtime.eu-west-1.amazonaws.com/openai/v1/chat/completions",
            api_key: None,
            configured_bearer: None,
            model: Some("bedrock/chat_completions/eu-west-1/openai.gpt-oss"),
            stream: Some(true),
            fake_stream: Some(false),
            region_inputs: RegionInputs::default(),
            now: UNIX_EPOCH,
        },
        source,
    )
    .await
    .unwrap();
    assert!(!options.contains_key("aws_region_name"));
    output
}

#[tokio::test]
async fn bedrock_openai_credential_identity_isolation() {
    let source = signer();
    let first = signed(&source, "first-fixture-secret").await;
    let second = signed(&source, "second-fixture-secret").await;
    let cached = signed(&source, "first-fixture-secret").await;
    assert_ne!(first.headers, second.headers);
    assert_eq!(first.headers, cached.headers);
    assert_eq!(source.credentials.calls.load(Ordering::SeqCst), 2);
    assert!(
        first
            .headers
            .iter()
            .any(|(name, value)| name == "Authorization"
                && value.contains("/eu-west-1/bedrock/aws4_request"))
    );
}

#[tokio::test]
async fn bedrock_openai_secret_safe_failure() {
    let source = signer();
    let signing_error = failed_signing(&source).await;
    assert!(matches!(signing_error, AuthError::Signing(_)));
    assert!(!format!("{signing_error:?}").contains("secret-fixture-value"));
    assert!(!signing_error.to_string().contains("secret-fixture-value"));
    let output = signed(&source, "secret-fixture-value").await;
    assert!(!format!("{output:?}").contains("secret-fixture-value"));
    assert!(!format!("{output:?}").contains("fixture-access"));
    let failure = error_class(
        "fixture failure".to_owned(),
        403,
        ErrorHeaders::Http(vec![(
            "Authorization".to_owned(),
            "secret-fixture-value".to_owned(),
        )]),
    )
    .unwrap();
    assert!(!format!("{failure:?}").contains("secret-fixture-value"));
    assert_eq!(failure.error.status_code, 403);
    assert_eq!(failure.error.message, "fixture failure");
    assert_eq!(
        failure.response_headers,
        vec![(
            "Authorization".to_owned(),
            "secret-fixture-value".to_owned()
        )]
    );
}

use crate::openai_invoke::auth::Signer;
use crate::signing::error::SigningError;
use rstest::rstest;

struct Probe {
    region: Option<&'static str>,
}

impl Signer for Probe {
    fn sign(
        &self,
        request: SignRequest<'_>,
    ) -> impl Future<Output = Result<AwsSignedRequest, SigningError>> {
        let region: Option<String> = request
            .optional_params
            .get("aws_region_name")
            .and_then(|value| serde_json::from_str(value.get()).unwrap());
        assert_eq!(region.as_deref(), self.region);
        assert_eq!(
            request.headers,
            &[("x-test".to_owned(), Some("keep".to_owned()))]
        );
        assert_eq!(request.api_base, "https://fixture.test");
        assert_eq!(request.stream, Some(true));
        assert_eq!(request.fake_stream, Some(false));
        assert_eq!(request.model, Some("bedrock/eu-west-1/model"));
        assert_eq!(request.now, UNIX_EPOCH);
        assert!(request.request_data.contains_key("input"));
        assert!(request.api_key.is_some());
        assert!(request.configured_bearer.is_some());
        ready(Ok(AwsSignedRequest {
            method: "POST".to_owned(),
            url: request.api_base.to_owned(),
            headers: Vec::new(),
            body: vec![1],
        }))
    }
}

#[rstest]
#[case::invoke(Surface::Invoke, "{}", None)]
#[case::runtime(Surface::Runtime, "{}", Some("eu-west-1"))]
#[case::explicit(
    Surface::Runtime,
    r#"{"aws_region_name":"us-east-1"}"#,
    Some("us-east-1")
)]
#[case::empty(Surface::Runtime, r#"{"aws_region_name":""}"#, Some(""))]
#[tokio::test]
async fn signer_receives_original_fields(
    #[case] surface: Surface,
    #[case] options: &str,
    #[case] expected: Option<&'static str>,
) {
    let parameters = serde_json::from_str(options).unwrap();
    let token = SecretString::from("fixture-token");
    let result = sign_request(
        surface,
        SignRequest {
            headers: &[("x-test".to_owned(), Some("keep".to_owned()))],
            optional_params: &parameters,
            request_data: &serde_json::from_str(r#"{"input":"hello"}"#).unwrap(),
            api_base: "https://fixture.test",
            api_key: Some(&token),
            configured_bearer: Some(&token),
            model: Some("bedrock/eu-west-1/model"),
            stream: Some(true),
            fake_stream: Some(false),
            region_inputs: RegionInputs::default(),
            now: UNIX_EPOCH,
        },
        &Probe { region: expected },
    )
    .await
    .unwrap();
    assert_eq!(result.body, vec![1]);
    assert_eq!(serde_json::to_string(&parameters).unwrap(), options);
}

async fn failed_signing(source: &AwsSigner<Source>) -> AuthError {
    let options =
        serde_json::from_str(r#"{"aws_secret_access_key":"secret-fixture-value"}"#).unwrap();
    sign_request(
        Surface::Runtime,
        SignRequest {
            headers: &[],
            optional_params: &options,
            request_data: &IndexMap::new(),
            api_base: "https://bedrock-runtime.eu-west-1.amazonaws.com",
            api_key: None,
            configured_bearer: None,
            model: Some("bedrock/eu-west-1/model"),
            stream: None,
            fake_stream: None,
            region_inputs: RegionInputs::default(),
            now: UNIX_EPOCH,
        },
        source,
    )
    .await
    .unwrap_err()
}
