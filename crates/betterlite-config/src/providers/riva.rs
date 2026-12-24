use crate::loader::EnvironmentLookup;
use crate::types::Config;
use secrecy::{ExposeSecret as _, SecretString};

#[expect(
    clippy::multiple_inherent_impl,
    reason = "Each provider keeps its settings resolver beside its own module; searchapi also resolves Config settings"
)]
impl Config {
    #[must_use]
    pub fn riva_dispatch_settings(
        lookup: &dyn EnvironmentLookup,
        api_base: Option<&str>,
        api_key: Option<&SecretString>,
    ) -> (Option<String>, Option<SecretString>) {
        let base = api_base
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                lookup
                    .lookup("NVIDIA_RIVA_API_BASE")
                    .filter(|value| !value.is_empty())
            });
        let key = api_key
            .filter(|value| !value.expose_secret().is_empty())
            .cloned()
            .or_else(|| {
                ["NVIDIA_RIVA_API_KEY", "NVIDIA_NIM_API_KEY"]
                    .into_iter()
                    .find_map(|name| lookup.lookup(name).filter(|value| !value.is_empty()))
                    .map(SecretString::from)
            });
        (base, key)
    }
}

mod tests;
