#![cfg(test)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use secrecy::SecretString;

use crate::s3_transport::signing::Credentials;

use super::{AwsCredentials, AwsCredentialsError, BoundCredentials, CredentialRequest};

pub(crate) fn test_credentials() -> Credentials {
    Credentials {
        access_key_id: SecretString::from("AKIATESTCREDENTIALS"),
        secret_access_key: SecretString::from("test-secret-access-key"),
        session_token: None,
    }
}

// answers fixed keys and records every request, so a test can prove what its logger asked for
#[derive(Default)]
pub(crate) struct RecordingAwsCredentials {
    pub(crate) requests: Mutex<Vec<CredentialRequest>>,
}

#[async_trait]
impl AwsCredentials for RecordingAwsCredentials {
    async fn resolve(
        &self,
        request: &CredentialRequest,
    ) -> Result<Credentials, AwsCredentialsError> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.clone());
        Ok(test_credentials())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("this test provides no AWS credentials")]
pub(crate) struct NoCredentials;

// the stub every CatalogInputs literal builds with: the catalog tests never reach a credential resolution
pub(crate) struct NoAwsCredentials;

#[async_trait]
impl AwsCredentials for NoAwsCredentials {
    async fn resolve(
        &self,
        _request: &CredentialRequest,
    ) -> Result<Credentials, AwsCredentialsError> {
        Err(AwsCredentialsError::Unresolved(Box::new(NoCredentials)))
    }
}

// stands in for the bedrock chain: configured keys win, then the AWS_* variables, and every request is recorded
pub(crate) struct EnvironmentChain {
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) requests: Mutex<Vec<CredentialRequest>>,
}

impl EnvironmentChain {
    pub(crate) fn new(environment: BTreeMap<String, String>) -> Self {
        Self {
            environment,
            requests: Mutex::new(Vec::new()),
        }
    }
}

fn settings_credentials(settings: &AwsSettings) -> Option<Credentials> {
    let access_key_id = settings.access_key_id.clone()?;
    let secret_access_key = settings.secret_access_key.clone()?;
    Some(Credentials {
        access_key_id,
        secret_access_key,
        session_token: settings.session_token.clone(),
    })
}

fn environment_credentials(environment: &BTreeMap<String, String>) -> Option<Credentials> {
    let access_key_id = environment
        .get("AWS_ACCESS_KEY_ID")
        .filter(|key| !key.is_empty())?;
    let secret_access_key = environment
        .get("AWS_SECRET_ACCESS_KEY")
        .filter(|key| !key.is_empty())?;
    let session_token = environment
        .get("AWS_SESSION_TOKEN")
        .filter(|token| !token.is_empty());
    Some(Credentials {
        access_key_id: SecretString::from(access_key_id.clone()),
        secret_access_key: SecretString::from(secret_access_key.clone()),
        session_token: session_token.map(|token| SecretString::from(token.clone())),
    })
}

#[async_trait]
impl AwsCredentials for EnvironmentChain {
    async fn resolve(
        &self,
        request: &CredentialRequest,
    ) -> Result<Credentials, AwsCredentialsError> {
        self.requests
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(request.clone());
        let configured = match request {
            CredentialRequest::GetCredentials(settings) => settings_credentials(settings.as_ref()),
            CredentialRequest::DefaultChain { keys, .. } => keys.clone(),
        };
        configured
            .or_else(|| environment_credentials(&self.environment))
            .ok_or_else(|| AwsCredentialsError::Unresolved(Box::new(NoCredentials)))
    }
}

// the S3 transport needs a Debug credential source, and the bound request carries the keys it will resolve
#[test]
fn bound_credentials_debug_names_the_request_without_the_keys() {
    let bound = BoundCredentials {
        aws: Arc::new(RecordingAwsCredentials::default()),
        request: CredentialRequest::DefaultChain {
            keys: Some(test_credentials()),
            region: Some("us-east-1".to_owned()),
        },
    };
    let shown = format!("{bound:?}");
    assert!(shown.contains("BoundCredentials"), "{shown}");
    assert!(shown.contains("DefaultChain"), "{shown}");
    assert!(!shown.contains("AKIATESTCREDENTIALS"), "{shown}");
}
