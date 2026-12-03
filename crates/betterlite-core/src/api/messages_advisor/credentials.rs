use async_trait::async_trait;
use betterlite_http::user_url::validate::{Resolve, UrlValidator};
use betterlite_models::decisions::Json;
use secrecy::{ExposeSecret as _, SecretString};

use super::super::messages_native_execute::error::MessagesExecuteError;
use super::error::raised;
use super::settings::AdvisorSettings;
use super::tool::AdvisorTool;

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

// litellm.messages' validate_url behind the one call _resolve_advisor_credentials makes.
#[async_trait]
pub trait AdvisorUrlValidation: Send + Sync {
    async fn check(&self, url: &str) -> Result<(), String>;
}

#[async_trait]
impl<Resolver> AdvisorUrlValidation for UrlValidator<Resolver>
where
    Resolver: Resolve,
{
    async fn check(&self, url: &str) -> Result<(), String> {
        let validated = self.validate_url(url).await;
        validated
            .map(|_validated| ())
            .map_err(|error| error.to_string())
    }
}

// The (api_key, api_base) override the advisor sub-call carries.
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
    tool: &AdvisorTool<'_>,
    settings: &AdvisorSettings,
    validation: &dyn AdvisorUrlValidation,
) -> Result<AdvisorCredentials, MessagesExecuteError> {
    if !settings.allow_client_side_credentials {
        return Ok(AdvisorCredentials::default());
    }
    let api_key = string_field(tool, "api_key")?;
    let api_base = string_field(tool, "api_base")?;
    let Some(base) = api_base else {
        return Ok(AdvisorCredentials {
            api_key: api_key.map(SecretString::from),
            api_base: None,
        });
    };
    let Some(key) = api_key.filter(|value| !value.is_empty()) else {
        return Err(raised("ValueError", API_BASE_WITHOUT_KEY.to_owned()));
    };
    if !base.starts_with("https://") {
        let message = format!(
            "advisor tool definition sets 'api_base'='{base}', which must use the https scheme."
        );
        return Err(raised("ValueError", message));
    }
    if settings.tls_verification_disabled {
        return Err(raised("ValueError", TLS_DISABLED.to_owned()));
    }
    if settings.user_url_validation
        && let Err(message) = validation.check(&base).await
    {
        return Err(raised("SSRFError", message));
    }
    Ok(AdvisorCredentials {
        api_key: Some(SecretString::from(key)),
        api_base: Some(base),
    })
}

fn string_field(
    tool: &AdvisorTool<'_>,
    name: &'static str,
) -> Result<Option<String>, MessagesExecuteError> {
    match tool.fields.get(name) {
        None | Some(Json::Null) => Ok(None),
        Some(Json::Text(value)) => Ok(Some(value.clone())),
        Some(Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_)) => {
            Err(MessagesExecuteError::FieldType {
                field: name,
                expected: "a string",
            })
        }
    }
}
