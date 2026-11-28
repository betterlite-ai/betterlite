use async_trait::async_trait;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_core::api::polly::speech::credentials::{CredentialResolver, CredentialSources};
use betterlite_core::api::polly::speech::error::SpeechError;
use betterlite_sigv4::credentials::Credentials;
use secrecy::SecretString;

use super::AwsCredentialChain;

// _sign_polly_request hands its ten credential arguments to get_credentials
#[async_trait]
impl CredentialResolver for AwsCredentialChain {
    async fn resolve(&self, sources: &CredentialSources<'_>) -> Result<Credentials, SpeechError> {
        let settings = AwsSettings {
            access_key_id: sources.aws_access_key_id.map(SecretString::from),
            secret_access_key: sources.aws_secret_access_key.map(SecretString::from),
            session_token: sources.aws_session_token.map(SecretString::from),
            region_name: sources.aws_region_name.map(str::to_owned),
            session_name: sources.aws_session_name.map(str::to_owned),
            profile_name: sources.aws_profile_name.map(str::to_owned),
            role_name: sources.aws_role_name.map(str::to_owned),
            web_identity_token: sources.aws_web_identity_token.map(SecretString::from),
            sts_endpoint: sources.aws_sts_endpoint.map(str::to_owned),
            external_id: sources.aws_external_id.map(str::to_owned),
            session_tags: None,
            role_arn: None,
            web_identity_token_file: None,
            bearer_token: None,
        };
        self.get_credentials(&settings, None)
            .await
            .map_err(|source| SpeechError::Credentials {
                source: Box::new(source),
            })
    }
}
