use std::collections::HashMap;
use std::time::UNIX_EPOCH;

use aws_credential_types::{
    Credentials,
    provider::{ProvideCredentials as _, SharedCredentialsProvider, error::CredentialsError},
};
use aws_sdk_sts::Client;
use aws_types::region::Region;

use super::McpSigV4Settings;
use super::error::McpSigV4Error;
use crate::aws_sources::NativeSources;

pub(super) const PROVIDER_NAME: &str = "mcp-sigv4";

pub(super) async fn assume_role(
    role_arn: &str,
    explicit: Option<Credentials>,
    settings: &McpSigV4Settings,
    region_name: &str,
    sources: &NativeSources,
) -> Result<Credentials, McpSigV4Error> {
    let seconds = sources
        .clock
        .now()
        .duration_since(UNIX_EPOCH)
        .map_err(|source| McpSigV4Error::ClockBeforeEpoch { source })?
        .as_secs();
    let session_name = settings
        .aws_session_name
        .clone()
        .unwrap_or_else(|| format!("litellm-mcp-{seconds}"));
    let loader = sources
        .sdk_loader(HashMap::from_iter(sources.environment.clone()))
        .region(Region::new(region_name.to_owned()));
    let config = match explicit {
        Some(credentials) => loader.credentials_provider(credentials).load().await,
        None => loader.load().await,
    };
    let response = Client::new(&config)
        .assume_role()
        .role_arn(role_arn)
        .role_session_name(session_name)
        .send()
        .await
        .map_err(|source| McpSigV4Error::AssumeRole {
            source: Box::new(source),
        })?;
    let temporary = response
        .credentials()
        .ok_or(McpSigV4Error::AssumeRoleWithoutCredentials)?;
    Ok(Credentials::new(
        temporary.access_key_id(),
        temporary.secret_access_key(),
        Some(temporary.session_token().to_owned()),
        None,
        PROVIDER_NAME,
    ))
}

pub(super) async fn get_credentials(
    sources: &NativeSources,
) -> Result<Option<SharedCredentialsProvider>, McpSigV4Error> {
    let config = sources
        .sdk_loader(HashMap::from_iter(sources.environment.clone()))
        .load()
        .await;
    let Some(provider) = config.credentials_provider() else {
        return Ok(None);
    };
    match provider.provide_credentials().await {
        Ok(_) => Ok(Some(provider)),
        Err(CredentialsError::CredentialsNotLoaded(_)) => Ok(None),
        Err(source) => Err(McpSigV4Error::Provider { source }),
    }
}
