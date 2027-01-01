use betterlite_config::{tls::VerifySetting, types::Config};

// A bool in the advisor settings; the newtype keeps struct_excessive_bools off the three switches
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdvisorFlag(pub bool);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvisorSettings {
    pub allow_client_side_credentials: bool,
    pub tls_verification_disabled: AdvisorFlag,
    // Fixed validators use this fallback. The proxy's validator reads the switch per advisor call.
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
            tls_verification_disabled: AdvisorFlag(matches!(
                config.litellm_settings.ssl_verify.as_ref(),
                Some(VerifySetting::Bool(false))
            )),
            user_url_validation: config.sections.user_url_policy.user_url_validation,
        }
    }
}
