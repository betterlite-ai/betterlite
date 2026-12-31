mod tests;

use std::collections::BTreeMap;

use secrecy::{ExposeSecret as _, SecretString};

// Caller-supplied environment values, so this module never reads std::env itself.
pub trait EnvironmentLookup {
    fn lookup(&self, name: &str) -> Option<String>;

    fn secret(&self, name: &str) -> Option<SecretString> {
        self.lookup(name).map(SecretString::from)
    }

    fn endpoint_key(
        &self,
        explicit: Option<&SecretString>,
        names: &[&str],
    ) -> Option<SecretString> {
        explicit.cloned().or_else(|| first_secret(self, names))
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
        first_secret(self, names)
    }
}

// An empty env var counts as unset, as docs/compatibility.md says for every environment value.
pub(crate) fn first_set<E>(env: &E, names: &[&str]) -> Option<String>
where
    E: EnvironmentLookup + ?Sized,
{
    names
        .iter()
        .find_map(|name| env.lookup(name).filter(|value| !value.is_empty()))
}

pub(crate) fn first_secret<E>(env: &E, names: &[&str]) -> Option<SecretString>
where
    E: EnvironmentLookup + ?Sized,
{
    names.iter().find_map(|name| {
        env.secret(name)
            .filter(|key| !key.expose_secret().is_empty())
    })
}
