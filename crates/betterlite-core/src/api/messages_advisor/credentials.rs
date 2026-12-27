use async_trait::async_trait;
use betterlite_http::user_url::error::UserUrlError;
use betterlite_http::user_url::validate::{Resolve, UrlValidator};
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;

use super::super::messages_native_execute::error::MessagesExecuteError;
use super::error::raised;
use super::settings::AdvisorSettings;
use super::tool::AdvisorConfig;
use super::wire::{Wire, owned};

const API_BASE_WITHOUT_KEY: &str = concat!(
    "advisor tool definition sets 'api_base' without 'api_key'. A ",
    "caller-supplied api_base is only honored alongside a ",
    "caller-supplied api_key, so the proxy's own credentials are ",
    "never sent to a caller-chosen destination."
);
const TLS_DISABLED: &str = concat!(
    "advisor tool definition sets 'api_base' but the proxy has TLS verification ",
    "disabled (litellm.ssl_verify=False), so a caller-supplied api_base can't be ",
    "safely validated against DNS rebinding."
);

// validate_url's refusal, kept whole so resolve can raise LiteLLM's SSRFError text.
#[derive(Debug, Error)]
pub enum AdvisorUrlError {
    #[error(transparent)]
    Rejected(#[from] UserUrlError),
}

// litellm.messages' validate_url behind the one call _resolve_advisor_credentials makes.
#[async_trait]
pub trait AdvisorUrlValidation: Send + Sync {
    fn tls_verification_disabled(&self, _model: &str, _base: &str) -> bool {
        false
    }

    fn validation_on(&self, fixed: bool) -> bool {
        fixed
    }

    async fn check(&self, url: &str) -> Result<(), AdvisorUrlError>;
}

#[async_trait]
impl<Resolver> AdvisorUrlValidation for UrlValidator<Resolver>
where
    Resolver: Resolve,
{
    fn validation_on(&self, fixed: bool) -> bool {
        Self::validation_on(self, fixed)
    }

    async fn check(&self, url: &str) -> Result<(), AdvisorUrlError> {
        self.validate_url(url)
            .await
            .map(|_validated| ())
            .map_err(AdvisorUrlError::from)
    }
}

#[derive(Clone, Default)]
pub struct AdvisorCredentials {
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
}

impl AdvisorCredentials {
    #[must_use]
    pub fn supplied(&self) -> bool {
        let key = self
            .api_key
            .as_ref()
            .is_some_and(|secret| !secret.expose_secret().is_empty());
        key || self.api_base.as_ref().is_some_and(|base| !base.is_empty())
    }
}

pub async fn resolve(
    config: &AdvisorConfig,
    settings: &AdvisorSettings,
    validation: &dyn AdvisorUrlValidation,
) -> Result<AdvisorCredentials, MessagesExecuteError> {
    if !settings.allow_client_side_credentials {
        return Ok(AdvisorCredentials::default());
    }
    let api_key = owned(config.api_key.as_ref(), "api_key", "a string")?;
    let api_base = owned(config.api_base.as_ref(), "api_base", "a string")?;
    let Some(base) = api_base else {
        return Ok(AdvisorCredentials {
            api_key,
            api_base: None,
        });
    };
    let Some(key) = api_key.filter(|secret| !secret.expose_secret().is_empty()) else {
        return Err(raised("ValueError", API_BASE_WITHOUT_KEY.to_owned()));
    };
    let mut effective = settings.clone();
    if let Some(Wire::Value(model)) = &config.model {
        effective.tls_verification_disabled.0 |= validation.tls_verification_disabled(model, &base);
    }
    validate_api_base(&base, &effective, validation).await?;
    Ok(AdvisorCredentials {
        api_key: Some(key),
        api_base: Some(base),
    })
}

pub async fn validate_api_base(
    base: &str,
    settings: &AdvisorSettings,
    validation: &dyn AdvisorUrlValidation,
) -> Result<(), MessagesExecuteError> {
    if !base.starts_with("https://") {
        let message = format!(
            "advisor tool definition sets 'api_base'='{base}', which must use the https scheme."
        );
        return Err(raised("ValueError", message));
    }
    if settings.tls_verification_disabled.0 {
        return Err(raised("ValueError", TLS_DISABLED.to_owned()));
    }
    if validation.validation_on(settings.user_url_validation)
        && let Err(error) = validation.check(base).await
    {
        return Err(raised("SSRFError", error.to_string()));
    }
    Ok(())
}
