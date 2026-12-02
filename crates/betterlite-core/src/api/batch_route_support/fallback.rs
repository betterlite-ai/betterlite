use betterlite_config::sections::batch_route_support::Settings;
use betterlite_error::proxy_exception::ProxyException;
use secrecy::{ExposeSecret as _, SecretString};

use crate::api::executed_batch_input::row::batch_error;

// _raise_not_found_when_openai_fallback_unservable: a provider-less request is a 404 unless some key can serve the fake fallback
pub fn check_fallback_unservable(
    requested_provider: Option<&str>,
    request_api_key: Option<&SecretString>,
    settings: &Settings,
    not_found_message: &str,
) -> Result<(), Box<ProxyException>> {
    if requested_provider.is_some() {
        return Ok(());
    }
    let request_key = request_api_key.is_some_and(|key| !key.expose_secret().is_empty());
    let configured_key = settings
        .api_key
        .as_ref()
        .is_some_and(|key| !key.expose_secret().is_empty());
    let configured_openai_key = settings
        .openai_key
        .as_ref()
        .is_some_and(|key| !key.expose_secret().is_empty());
    let environment_key = settings
        .openai_api_key
        .as_ref()
        .is_some_and(|key| !key.expose_secret().is_empty());
    if request_key || configured_key || configured_openai_key || environment_key {
        return Ok(());
    }
    Err(Box::new(batch_error(404, not_found_message)))
}
