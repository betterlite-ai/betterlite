use std::time::Duration;

use betterlite_config::sections::bedrock_settings::AwsSettings;
use betterlite_http::aws_sources::NativeSources;
use betterlite_sigv4::credentials::Credentials as SigV4Credentials;

// the restriction lints deny pub use, so the old import paths are kept as aliases
pub type Credentials = SigV4Credentials;
pub type SourceError = betterlite_http::aws_sources::SourceError;

#[derive(Debug, Clone)]
pub struct ResolvedCredentials {
    pub credentials: Credentials,
    pub cache_ttl: Option<Duration>,
}

pub async fn resolve_local_credentials(
    settings: &AwsSettings,
    native: &NativeSources,
) -> Result<ResolvedCredentials, SourceError> {
    if settings.profile_name.is_some() {
        return Ok(ResolvedCredentials {
            credentials: native.load(settings).await?,
            cache_ttl: None,
        });
    }
    if let (Some(access), Some(secret)) = (&settings.access_key_id, &settings.secret_access_key)
        && (settings.session_token.is_some() || settings.region_name.is_some())
    {
        return Ok(ResolvedCredentials {
            credentials: Credentials {
                access_key_id: access.clone(),
                secret_access_key: secret.clone(),
                session_token: settings.session_token.clone(),
            },
            cache_ttl: settings
                .session_token
                .is_none()
                .then_some(Duration::from_mins(59)),
        });
    }
    Ok(ResolvedCredentials {
        credentials: native.load(settings).await?,
        cache_ttl: None,
    })
}

#[must_use]
pub const fn auth_selector_presence(inputs: &AwsSettings) -> [bool; 5] {
    [
        inputs.web_identity_token.is_some()
            && inputs.role_name.is_some()
            && inputs.session_name.is_some(),
        inputs.role_name.is_some(),
        inputs.profile_name.is_some(),
        inputs.access_key_id.is_some()
            && inputs.secret_access_key.is_some()
            && inputs.session_token.is_some(),
        inputs.access_key_id.is_some()
            && inputs.secret_access_key.is_some()
            && inputs.region_name.is_some(),
    ]
}
