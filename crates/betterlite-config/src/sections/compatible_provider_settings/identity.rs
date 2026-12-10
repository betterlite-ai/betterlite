use secrecy::{ExposeSecret as _, SecretString};

use super::{DEFAULT_COMETAPI_API_BASE, Settings};

pub(super) fn resolve_cometapi(
    settings: &Settings,
    api_base: Option<&str>,
    api_key: Option<&SecretString>,
) -> (Option<String>, Option<SecretString>) {
    let base = first_text([
        api_base,
        settings.api_base.as_deref(),
        settings.cometapi_api_base.as_deref(),
        None,
    ])
    .unwrap_or_else(|| DEFAULT_COMETAPI_API_BASE.to_owned());
    let key = first_secret([
        api_key,
        settings.cometapi_key.as_ref(),
        settings.cometapi_credentials.api_key.as_ref(),
        settings.api_key.as_ref(),
    ]);
    (Some(base), key)
}

pub(super) fn resolve_compactifai(
    settings: &Settings,
    api_base: Option<&str>,
    api_key: Option<&SecretString>,
) -> (Option<String>, Option<SecretString>) {
    let (base, host_key) = settings
        .host_identity
        .resolve_compactifai(api_base, api_key);
    let key = first_secret([Some(&host_key), settings.api_key.as_ref(), None, None]);
    (Some(base), key)
}

pub(super) fn resolve_gdc(
    settings: &Settings,
    api_base: Option<&str>,
    api_key: Option<&SecretString>,
) -> (Option<String>, Option<SecretString>) {
    let configured_base = settings.gdc_api_base.as_deref().or(settings
        .gdc
        .global
        .gdc_api_base
        .as_deref());
    let base = first_text([
        api_base,
        configured_base,
        settings.gdc_api_base_environment.as_deref(),
        settings.api_base.as_deref(),
    ]);
    let key = first_secret([
        api_key,
        settings.gdc_key.as_ref(),
        settings.gdc_api_key_environment.as_ref(),
        settings.api_key.as_ref(),
    ]);
    (base, key)
}

pub(super) fn resolve_bytez(
    settings: &Settings,
    api_key: Option<&SecretString>,
) -> (Option<String>, Option<SecretString>) {
    let key = first_secret([
        api_key,
        settings.bytez_key.as_ref(),
        settings.bytez_api_key_environment.as_ref(),
        settings.api_key.as_ref(),
    ]);
    (None, key)
}

fn first_text(values: [Option<&str>; 4]) -> Option<String> {
    values
        .into_iter()
        .flatten()
        .find(|value| !value.is_empty())
        .map(str::to_owned)
}

fn first_secret(values: [Option<&SecretString>; 4]) -> Option<SecretString> {
    values
        .into_iter()
        .flatten()
        .find(|key| !key.expose_secret().is_empty())
        .cloned()
}
