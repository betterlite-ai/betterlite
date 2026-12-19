use super::error::rejection;
use betterlite_config::sections::password_login::Settings;
use betterlite_error::proxy_exception::ProxyException;
use secrecy::{ExposeSecret as _, SecretString};
use subtle::ConstantTimeEq as _;

pub fn get_ui_credentials<'settings>(
    settings: &'settings Settings,
    master: Option<&'settings SecretString>,
) -> Result<(&'settings str, &'settings SecretString), Box<ProxyException>> {
    let password = settings.password.as_ref().or(master).ok_or_else(|| {
        Box::new(rejection(
            500,
            "UI_PASSWORD",
            "Configure a UI password or master key.",
        ))
    })?;
    Ok((&settings.username, password))
}

pub fn matches_credentials(
    settings: &Settings,
    master: Option<&SecretString>,
    username: &str,
    password: &SecretString,
) -> Result<bool, Box<ProxyException>> {
    let (expected_name, expected_password) = get_ui_credentials(settings, master)?;
    let name_matches = username.as_bytes().ct_eq(expected_name.as_bytes());
    let password_matches = password
        .expose_secret()
        .as_bytes()
        .ct_eq(expected_password.expose_secret().as_bytes());
    Ok(bool::from(name_matches & password_matches))
}
