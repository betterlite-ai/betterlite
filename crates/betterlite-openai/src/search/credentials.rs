use std::collections::BTreeMap;

use betterlite_config::loader::EnvironmentLookup;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use secrecy::{ExposeSecret as _, SecretString};
use thiserror::Error;
use url::{Position, Url};

use live::{CallCredential, CredentialReadError, read_name, store_answer};

pub mod live;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum CredentialError {
    #[error(
        "refusing to send the server-configured {credential} to the caller-supplied api_base '{api_base}'; pass an explicit api_key when overriding api_base for this search provider"
    )]
    UntrustedBase {
        credential: &'static str,
        api_base: String,
    },
}
#[derive(Debug, Clone, Copy)]
pub struct ServerCredential {
    pub key_vars: &'static [&'static str],
    pub base_var: Option<&'static str>,
    pub default_base: Option<&'static str>,
}
impl ServerCredential {
    pub fn resolve(
        &self,
        caller_key: Option<SecretString>,
        caller_base: Option<&str>,
        lookup: &dyn EnvironmentLookup,
    ) -> Result<Option<SecretString>, CredentialError> {
        if let Some(key) = caller_key.filter(|key| !key.expose_secret().is_empty()) {
            return Ok(Some(key));
        }
        let Some((credential, _)) = self.key_vars.split_first() else {
            return Ok(None);
        };
        let Some(server_key) = self
            .key_vars
            .iter()
            .find_map(|name| lookup.lookup(name).filter(|value| !value.is_empty()))
            .map(SecretString::from)
        else {
            return Ok(None);
        };
        match caller_base.filter(|base| !base.is_empty()) {
            Some(api_base) if !self.is_trusted(api_base, lookup) => {
                Err(CredentialError::UntrustedBase {
                    credential,
                    api_base: api_base.to_owned(),
                })
            }
            Some(_) | None => Ok(Some(server_key)),
        }
    }

    fn is_trusted(&self, api_base: &str, lookup: &dyn EnvironmentLookup) -> bool {
        let Some(candidate) = Url::parse(api_base)
            .ok()
            .map(|parsed| parsed[Position::BeforeUsername..Position::AfterPort].to_lowercase())
            .filter(|host| !host.is_empty())
        else {
            return false;
        };
        let override_base = self.base_var.and_then(|name| lookup.lookup(name));
        [self.default_base, override_base.as_deref()]
            .into_iter()
            .flatten()
            .filter(|base| !base.is_empty())
            .any(|base| {
                Url::parse(base)
                    .ok()
                    .map(|parsed| {
                        parsed[Position::BeforeUsername..Position::AfterPort].to_lowercase()
                    })
                    .as_ref()
                    == Some(&candidate)
            })
    }

    // resolve_server_api_key's walk: a caller key reads nothing, else the names in order until one answers
    pub async fn read_key(
        &self,
        call: &CallCredential<'_>,
        secrets: &LiveSecrets,
        answers: &mut BTreeMap<String, String>,
    ) -> Result<bool, CredentialReadError> {
        let caller_key = call
            .api_key
            .is_some_and(|key| !key.expose_secret().is_empty());
        let Some(first) = self.key_vars.first().copied().filter(|_| !caller_key) else {
            return Ok(false);
        };
        for name in self.key_vars.iter().copied() {
            let answer = secrets
                .secret_str(name)
                .await
                .map_err(|source| CredentialReadError { name, source })?;
            if answer.is_some() {
                // resolve and the provider loads take the first set name, so the answer stands under the first one
                return Ok(store_answer(first, answer, answers));
            }
        }
        Ok(false)
    }

    // get_complete_url reads the base for an unset caller base, the trust check for a caller base meeting a server key
    pub async fn read_base(
        &self,
        call: &CallCredential<'_>,
        server_key: bool,
        secrets: &LiveSecrets,
        answers: &mut BTreeMap<String, String>,
    ) -> Result<bool, CredentialReadError> {
        match self.base_var {
            Some(name) if server_key || call.api_base.is_none_or(str::is_empty) => {
                read_name(secrets, name, answers).await
            }
            Some(_) | None => Ok(false),
        }
    }
}
