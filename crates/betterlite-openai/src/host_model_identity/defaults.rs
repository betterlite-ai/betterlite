use secrecy::{ExposeSecret as _, SecretString};

const CLARIFAI_BASE: &str = "https://api.clarifai.com/v2/ext/openai/v1";
const COMPACTIFAI_BASE: &str = "https://api.compactif.ai/v1";
const DATAROBOT_BASE: &str = "https://app.datarobot.com";
const FAKE_KEY: &str = "fake-api-key";

#[must_use]
pub fn resolve_clarifai(base: Option<&str>, key: Option<&SecretString>) -> (String, SecretString) {
    (
        resolved_base(base, CLARIFAI_BASE),
        key.cloned().unwrap_or_default(),
    )
}

#[must_use]
pub fn resolve_compactifai(
    base: Option<&str>,
    key: Option<&SecretString>,
) -> (String, SecretString) {
    (
        resolved_base(base, COMPACTIFAI_BASE),
        key.cloned().unwrap_or_default(),
    )
}

#[must_use]
pub fn resolve_datarobot(base: Option<&str>, key: Option<&SecretString>) -> (String, SecretString) {
    let token = match key {
        Some(value) if !value.expose_secret().is_empty() => value.clone(),
        Some(_) | None => SecretString::from(FAKE_KEY),
    };
    (resolved_base(base, DATAROBOT_BASE), token)
}

fn resolved_base(explicit: Option<&str>, default: &str) -> String {
    explicit
        .filter(|base| !base.is_empty())
        .unwrap_or(default)
        .to_owned()
}
