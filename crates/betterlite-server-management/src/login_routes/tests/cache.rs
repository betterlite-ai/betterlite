use crate::login_return::cache::{LoginCode, LoginCodeCache, LoginCodeCacheError};
use crate::login_routes::cache::{CacheError, ExchangeCache, StoredCode, TokenResponse};
use async_trait::async_trait;
use betterlite_auth::auth_cache::AuthCacheError;
use betterlite_auth::auth_cache::payload::PayloadError;
use secrecy::SecretString;
use std::io;
use std::sync::Mutex;
use tokio::sync::Barrier;

#[derive(Default)]
pub(super) struct RecordingCache {
    pub writes: Mutex<Vec<(String, String)>>,
    pub stored: Mutex<Option<SecretString>>,
    pub failure: bool,
    pub http_failure: Option<u16>,
    pub rendezvous: Option<Barrier>,
    pub events: Mutex<Vec<&'static str>>,
}

#[async_trait]
impl LoginCodeCache for RecordingCache {
    async fn store(
        &self,
        key: &str,
        value: &LoginCode,
        ttl_seconds: f64,
    ) -> Result<(), LoginCodeCacheError> {
        self.writes
            .lock()
            .unwrap()
            .push((key.to_owned(), ttl_seconds.to_string()));
        if self.failure {
            let source = serde_json::Error::io(io::Error::other("unavailable"));
            return Err(LoginCodeCacheError::Local(AuthCacheError::Payload(
                Box::new(PayloadError::Json(source)),
            )));
        }
        let payload = TokenResponse {
            token: value.token.clone(),
            redirect_url: value.redirect_url.clone(),
        };
        *self.stored.lock().unwrap() =
            Some(SecretString::from(serde_json::to_string(&payload).unwrap()));
        Ok(())
    }
}

#[async_trait]
impl ExchangeCache for RecordingCache {
    async fn read(&self, _key: &str) -> Result<Option<StoredCode>, CacheError> {
        self.events.lock().unwrap().push("read");
        if self.failure {
            return Err(CacheError::Malformed);
        }
        if let Some(status) = self.http_failure {
            return Err(CacheError::Http {
                status,
                detail: "cache upstream failure".to_owned(),
                param: None,
            });
        }
        let value = self.stored.lock().unwrap().clone();
        if let Some(barrier) = &self.rendezvous {
            barrier.wait().await;
        }
        Ok(value.map(StoredCode::Encoded))
    }
    async fn delete(&self, _key: &str) -> Result<(), CacheError> {
        self.events.lock().unwrap().push("delete");
        self.stored.lock().unwrap().take();
        Ok(())
    }
}
