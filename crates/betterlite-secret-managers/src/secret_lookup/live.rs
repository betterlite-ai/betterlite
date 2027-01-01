use std::collections::BTreeMap;
use std::future::pending;
use std::sync::Arc;

use secrecy::{ExposeSecret as _, SecretString};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::error::Elapsed;
use tokio::time::{Instant, timeout_at};

use super::error::SecretLookupError;
use super::{Environment, ManagerSource, ReadMode, SecretLookup, SecretValue};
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

impl SecretLookup {
    async fn live_str(
        &self,
        environment: &Environment,
        name: &str,
        mode: ReadMode,
    ) -> Result<Option<SecretString>, SecretLookupError> {
        let value = self
            .resolve_with_mode(ManagerSource::Live, environment, name, mode)
            .await?;
        Ok(value
            .and_then(SecretValue::into_text)
            .filter(|text| !text.expose_secret().is_empty()))
    }
}

impl LiveSecrets {
    // get_secret_str, with an empty text read as unset
    pub async fn secret_str(&self, name: &str) -> Result<Option<SecretString>, SecretLookupError> {
        let environment = self.environment.lock().await.clone();
        self.lookup
            .live_str(&environment, name, ReadMode::Standard)
            .await
    }

    pub async fn secret_str_until(
        &self,
        name: &str,
        deadline: Instant,
    ) -> Result<Result<Option<SecretString>, SecretLookupError>, Elapsed> {
        let lookup = async {
            let environment = self.environment.lock().await.clone();
            // timeout_at polls its future first, even if the lock became available after expiry.
            if Instant::now() < deadline {
                let result = self
                    .lookup
                    .live_str(&environment, name, ReadMode::Bounded)
                    .await;
                if Instant::now() < deadline {
                    return result;
                }
            }
            pending().await
        };
        timeout_at(deadline, lookup).await
    }

    // get_secret_bool: a boolean as given, a text through text_to_bool
    pub async fn secret_bool(&self, name: &str) -> Result<Option<bool>, SecretLookupError> {
        let environment = self.environment.lock().await.clone();
        let secret = self.lookup.get_secret(&environment, name, None).await?;
        Ok(secret.as_ref().and_then(SecretValue::as_bool))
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
        let environment = self.environment.lock().await.clone();
        let secret = self
            .lookup
            .get_secret(&environment, name, None)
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
        let environment = self.environment.lock().await.clone();
        let secret = self.lookup.get_secret_str(&environment, name, None).await?;
        Ok(secret.map(|text| text.expose_secret().to_owned()))
    }
}
