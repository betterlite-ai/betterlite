use super::resolved_identity;
use secrecy::SecretString;
#[must_use]
pub fn chat_identity(
    api_base: Option<&str>,
    api_key: Option<&SecretString>,
) -> (String, Option<SecretString>) {
    let base = api_base
        .filter(|value| !value.is_empty())
        .unwrap_or("https://api.aimlapi.com/v1");
    resolved_identity(base, api_key)
}
