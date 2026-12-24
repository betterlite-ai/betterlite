use betterlite_config::sections::bedrock_settings::AwsSettings;
use secrecy::{ExposeSecret as _, SecretString};

#[derive(Debug, thiserror::Error)]
#[error("could not freeze legacy Bedrock credentials")]
pub struct ExtractionError;

#[derive(Debug)]
pub struct Frozen {
    pub access_key: Option<SecretString>,
    pub secret_key: Option<SecretString>,
    pub token: Option<SecretString>,
    pub region: Option<String>,
}

// The native binding owns the client. Never deserialize a client from an HTTP request.
#[rustfmt::skip]
pub fn extract<F>(client: &mut Option<F>, settings: &mut AwsSettings) -> Result<(), ExtractionError> where F: FnOnce() -> Result<Frozen, ExtractionError>, {
    let Some(freeze) = client.take() else {
        return Ok(());
    };
    tracing::warn!(
        "'aws_bedrock_client' is a deprecated param. Please move to another auth method - https://docs.litellm.ai/docs/providers/bedrock#boto3---authentication."
    );
    let frozen = freeze()?;
    for (incoming, field) in [
        (frozen.access_key, &mut settings.access_key_id),
        (frozen.secret_key, &mut settings.secret_access_key),
        (frozen.token, &mut settings.session_token),
    ] {
        if let Some(value) = incoming.filter(|secret| !secret.expose_secret().is_empty()) {
            *field = Some(value);
        }
    }
    settings.region_name = settings.region_name.take().or(frozen.region);
    Ok(())
}
