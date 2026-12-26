use std::collections::BTreeMap;
use std::sync::Arc;

use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;
use tokio::sync::Mutex as AsyncMutex;

use super::error::SecretLookupError;
use super::{SecretLookup, SecretValue, text_to_bool};
use error::SecretTextError;

pub mod error;
#[cfg(any(test, feature = "testing"))]
pub mod fake;
mod tests;

// the lookup whose manager cell the reloads replace and the live environment map the database overlay writes
#[derive(Clone)]
pub struct LiveSecrets {
    pub lookup: Arc<SecretLookup>,
    pub environment: Arc<AsyncMutex<BTreeMap<String, String>>>,
}

impl LiveSecrets {
    // get_secret over a copy of the live map, so the guard is gone before the lookup runs on the blocking pool
    pub async fn secret(&self, name: &str) -> Result<Option<SecretValue>, SecretLookupError> {
        let environment = self.environment.lock().await.clone();
        let lookup = Arc::clone(&self.lookup);
        let secret_name = name.to_owned();
        let read = Handle::current()
            .spawn_blocking(move || lookup.get_secret(&environment, &secret_name, None));
        read.await
            .map_err(|source| SecretLookupError::ReadTask { source })?
    }

    // get_secret_str, with an empty text read as unset
    pub async fn secret_str(&self, name: &str) -> Result<Option<SecretString>, SecretLookupError> {
        match self.secret(name).await? {
            Some(SecretValue::Text(text)) if !text.expose_secret().is_empty() => Ok(Some(text)),
            Some(SecretValue::Text(_) | SecretValue::Bool(_)) | None => Ok(None),
        }
    }

    // get_secret_bool: a boolean as given, a text through text_to_bool
    pub async fn secret_bool(&self, name: &str) -> Result<Option<bool>, SecretLookupError> {
        match self.secret(name).await? {
            Some(SecretValue::Bool(flag)) => Ok(Some(flag)),
            Some(SecretValue::Text(text)) => Ok(text_to_bool(text.expose_secret())),
            None => Ok(None),
        }
    }

    // get_secret_str(A) or get_secret_str(B): the names after the first set one are never read
    pub async fn first_str(
        &self,
        names: &[&str],
    ) -> Result<Option<SecretString>, SecretLookupError> {
        for name in names {
            if let Some(secret) = self.secret_str(name).await? {
                return Ok(Some(secret));
            }
        }
        Ok(None)
    }

    // get_secret into a str slot, where a boolean is outside the type the slot takes
    pub async fn secret_text(&self, name: &str) -> Result<Option<SecretString>, SecretTextError> {
        let secret = self
            .secret(name)
            .await
            .map_err(|source| SecretTextError::Lookup {
                name: name.to_owned(),
                source,
            })?;
        match secret {
            Some(SecretValue::Text(text)) if !text.expose_secret().is_empty() => Ok(Some(text)),
            Some(SecretValue::Text(_)) | None => Ok(None),
            Some(SecretValue::Bool(_)) => Err(SecretTextError::NotText {
                name: name.to_owned(),
            }),
        }
    }

    // isinstance(get_secret(name), str): a text as written, an empty one included
    pub async fn secret_if_text(&self, name: &str) -> Result<Option<String>, SecretLookupError> {
        match self.secret(name).await? {
            Some(SecretValue::Text(text)) => Ok(Some(text.expose_secret().to_owned())),
            Some(SecretValue::Bool(_)) | None => Ok(None),
        }
    }
}
