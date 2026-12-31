mod tests;

use std::collections::BTreeMap;

use secrecy::{ExposeSecret as _, SecretString};

// Caller-supplied environment values, so this module never reads std::env itself.
pub trait EnvironmentLookup {
    fn lookup(&self, name: &str) -> Option<String>;

    fn secret(&self, name: &str) -> Option<SecretString> {
        self.lookup(name).map(SecretString::from)
    }

    fn first_secret(&self, names: &[&str]) -> Option<SecretString> {
        names
            .iter()
            .filter_map(|name| self.secret(name))
            .find(|key| !key.expose_secret().is_empty())
    }

    fn endpoint_key(
        &self,
        explicit: Option<&SecretString>,
        names: &[&str],
    ) -> Option<SecretString> {
        explicit.cloned().or_else(|| self.first_secret(names))
    }
}

impl EnvironmentLookup for BTreeMap<String, String> {
    fn lookup(&self, name: &str) -> Option<String> {
        self.get(name).cloned()
    }

    // Plain get_llm_provider endpoint branches read the environment even for an explicit key.
    fn endpoint_key(
        &self,
        _explicit: Option<&SecretString>,
        names: &[&str],
    ) -> Option<SecretString> {
        self.first_secret(names)
    }
}

// An empty env var counts as unset, as docs/compatibility.md says for every environment value.
#[must_use]
pub fn first_set<E>(env: &E, names: &[&str]) -> Option<String>
where
    E: EnvironmentLookup + ?Sized,
{
    names
        .iter()
        .find_map(|name| env.lookup(name).filter(|value| !value.is_empty()))
}
