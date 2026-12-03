use betterlite_config::tls::VerifySetting;
use betterlite_config::types::Config;

// The resolved settings the advisor reads; every value comes from the production config.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvisorSettings {
    pub allow_client_side_credentials: bool,
    pub tls_verification_disabled: bool,
    pub user_url_validation: bool,
}

impl AdvisorSettings {
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            allow_client_side_credentials: config
                .sections
                .request_body_safety
                .allow_client_side_credentials,
            tls_verification_disabled: matches!(
                config.litellm_settings.ssl_verify.as_ref(),
                Some(VerifySetting::Bool(false))
            ),
            user_url_validation: config.sections.user_url_policy.user_url_validation,
        }
    }
}
