use aws_credential_types::provider::error::CredentialsError;
use betterlite_bedrock::aws_settings::sources::Credentials;
use betterlite_bedrock::credentials::chain::AwsCredentialChain;
use betterlite_bedrock::credentials::error::CredentialError;
use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials;
use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_http::aws_sources::SourceError;

pub(super) struct Chain<'call>(pub(super) &'call AwsCredentialChain);

impl RealtimeCredentials for Chain<'_> {
    async fn resolve(
        &self,
        settings: &AwsSettings,
        region: &str,
    ) -> Result<Option<Credentials>, CredentialError> {
        match self.0.resolve_with_region(settings, Some(region)).await {
            Ok(credentials) => Ok(Some(credentials)),
            Err(
                CredentialError::MissingCredentials
                | CredentialError::Source(
                    SourceError::MissingProvider
                    | SourceError::Provider(CredentialsError::CredentialsNotLoaded(_)),
                ),
            ) => Ok(None),
            Err(error) => Err(error),
        }
    }
}
