use std::sync::Arc;

use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_http::aws_sources::SourceError;

// B10213 resolves Bedrock credentials through this trait, and the chain's missing provider is a session without credentials
pub(crate) struct ChainCredentials(pub(crate) Arc<AwsCredentialChain>);

impl RealtimeCredentials for ChainCredentials {
    #[cfg_attr(test, mutants::skip)]
    async fn resolve(
        &self,
        settings: &AwsSettings,
        region: &str,
    ) -> Result<Option<Credentials>, CredentialError> {
        match self.0.resolve_with_region(settings, Some(region)).await {
            Ok(credentials) => Ok(Some(credentials)),
            Err(CredentialError::Source(SourceError::MissingProvider)) => Ok(None),
            Err(error) => Err(error),
        }
    }
}
