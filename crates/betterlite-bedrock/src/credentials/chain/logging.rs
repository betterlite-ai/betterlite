use async_trait::async_trait;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_logging::aws_credentials::{AwsCredentials, AwsCredentialsError, CredentialRequest};
use betterlite_logging::s3_transport::signing::Credentials;

use super::AwsCredentialChain;

#[async_trait]
impl AwsCredentials for AwsCredentialChain {
    async fn resolve(
        &self,
        request: &CredentialRequest,
    ) -> Result<Credentials, AwsCredentialsError> {
        match request {
            CredentialRequest::GetCredentials(settings) => self
                .get_credentials(settings.as_ref(), None)
                .await
                .map_err(|source| AwsCredentialsError::Unresolved(Box::new(source))),
            CredentialRequest::DefaultChain {
                keys: Some(keys), ..
            } => Ok(keys.clone()),
            CredentialRequest::DefaultChain { keys: None, region } => {
                // boto3's default chain reads its own AWS_* variables, so only the region comes from the request
                let settings = AwsSettings {
                    access_key_id: None,
                    secret_access_key: None,
                    session_token: None,
                    region_name: region.clone(),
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
                };
                self.native
                    .load(&settings)
                    .await
                    .map_err(|source| AwsCredentialsError::Unresolved(Box::new(source)))
            }
        }
    }
}
