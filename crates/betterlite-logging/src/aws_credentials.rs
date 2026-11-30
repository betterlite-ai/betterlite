use std::error::Error as StdError;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use secrecy::SecretString;

use crate::s3_transport::signing::{CredentialError, CredentialSource, Credentials};

pub(crate) mod tests;

// GetCredentials stands for BaseAWSLLM.get_credentials; DefaultChain for a boto3 client built with optional static keys
#[derive(Clone, Debug)]
pub enum CredentialRequest {
    // boxed to satisfy the denied clippy::large_enum_variant lint
    GetCredentials(Box<AwsSettings>),
    DefaultChain {
        keys: Option<Credentials>,
        region: Option<String>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum AwsCredentialsError {
    #[error("AWS credentials could not be resolved")]
    Unresolved(#[source] Box<dyn StdError + Send + Sync>),
}

#[async_trait]
pub trait AwsCredentials: Send + Sync {
    async fn resolve(
        &self,
        request: &CredentialRequest,
    ) -> Result<Credentials, AwsCredentialsError>;
}

#[derive(Debug, thiserror::Error)]
#[error("an access key and a secret access key must be given together")]
pub(crate) struct PartialKeyPair;

// boto3 refuses an explicit access key without its secret, so only a complete pair travels as keys
pub(crate) fn default_chain_request(
    access_key_id: Option<&SecretString>,
    secret_access_key: Option<&SecretString>,
    session_token: Option<&SecretString>,
    region: Option<String>,
) -> Result<CredentialRequest, AwsCredentialsError> {
    let keys = match (access_key_id, secret_access_key) {
        (Some(given_key), Some(given_secret)) => Some(Credentials {
            access_key_id: given_key.clone(),
            secret_access_key: given_secret.clone(),
            session_token: session_token.cloned(),
        }),
        (None, None) => None,
        (Some(_), None) | (None, Some(_)) => {
            return Err(AwsCredentialsError::Unresolved(Box::new(PartialKeyPair)));
        }
    };
    Ok(CredentialRequest::DefaultChain { keys, region })
}

// s3_transport's seam, bound to one request so the S3 transport keeps asking a CredentialSource
pub struct BoundCredentials {
    pub aws: Arc<dyn AwsCredentials>,
    pub request: CredentialRequest,
}

impl fmt::Debug for BoundCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BoundCredentials")
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

impl CredentialSource for BoundCredentials {
    fn resolve(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<Credentials, CredentialError>> + Send + '_>> {
        Box::pin(async move {
            self.aws
                .resolve(&self.request)
                .await
                .map_err(CredentialError::from)
        })
    }
}
