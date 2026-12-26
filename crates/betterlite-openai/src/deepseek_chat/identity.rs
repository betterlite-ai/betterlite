use crate::hosted_chat_options::resolved_identity;
use secrecy::SecretString;

pub const DEFAULT_API_BASE: &str = "https://api.deepseek.com/beta";

const COMPLETIONS_SUFFIX: &str = "/chat/completions";

#[must_use]
pub fn complete_url(api_base: Option<&str>) -> String {
    let base = api_base
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_API_BASE);
    if base.ends_with(COMPLETIONS_SUFFIX) {
        return base.to_owned();
    }
    format!("{base}{COMPLETIONS_SUFFIX}")
}

#[must_use]
pub fn resolve(
    api_base: Option<&str>,
    api_key: Option<&SecretString>,
) -> (String, Option<SecretString>) {
    let base = api_base
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_API_BASE);
    resolved_identity(base, api_key)
}
