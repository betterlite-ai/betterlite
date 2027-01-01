use betterlite_config::sections::compatible_provider_settings::DEFAULT_COMPACTIFAI_API_BASE;
use secrecy::{ExposeSecret as _, SecretString};

// the public base and key a get_llm_provider arm ends its `or` chain with
#[derive(Debug, Clone, Copy)]
pub struct HostDefaults {
    pub base: &'static str,
    pub key: Option<&'static str>,
}

pub const CLARIFAI: HostDefaults = HostDefaults {
    base: "https://api.clarifai.com/v2/ext/openai/v1",
    key: Some(""),
};

pub const COMPACTIFAI: HostDefaults = HostDefaults {
    base: DEFAULT_COMPACTIFAI_API_BASE,
    key: Some(""),
};

pub const DATAROBOT: HostDefaults = HostDefaults {
    base: "https://app.datarobot.com",
    key: Some("fake-api-key"),
};

// the router attempt already read the provider's variables, so this rerun keeps a passed value and skips an empty one as `or` does
#[must_use]
pub fn resolve(
    api_base: Option<&str>,
    api_key: Option<&SecretString>,
    defaults: HostDefaults,
) -> (String, Option<SecretString>) {
    let base = api_base
        .filter(|value| !value.is_empty())
        .unwrap_or(defaults.base)
        .to_owned();
    let key = api_key
        .filter(|value| !value.expose_secret().is_empty())
        .cloned()
        .or_else(|| defaults.key.map(|text| SecretString::from(text.to_owned())));
    (base, key)
}
