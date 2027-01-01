use std::collections::BTreeMap;

pub const API_KEY_VARIABLE: &str = "HUMANLOOP_API_KEY";
pub const CACHE_TTL_VARIABLE: &str = "HUMANLOOP_PROMPT_CACHE_TTL_SECONDS";
pub const DEFAULT_CACHE_TTL_SECONDS: u64 = 60;

#[derive(Clone, Copy, Debug)]
pub struct HumanloopSettings {
    pub cache_ttl_seconds: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error(transparent)]
    CacheTtl(#[from] betterlite_env::EnvError),
}

impl HumanloopSettings {
    // LiteLLM reads the TTL with os.getenv at import, so it stays on the startup environment
    pub fn from_environment(environment: &BTreeMap<String, String>) -> Result<Self, SettingsError> {
        let cache_ttl_seconds = environment
            .get(CACHE_TTL_VARIABLE)
            .map(|text| betterlite_env::number::<u64>(CACHE_TTL_VARIABLE, text))
            .transpose()?
            .flatten()
            .unwrap_or(DEFAULT_CACHE_TTL_SECONDS);
        Ok(Self { cache_ttl_seconds })
    }
}
