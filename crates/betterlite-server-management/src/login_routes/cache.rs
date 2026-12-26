use crate::login_return::cache::{LoginCodeCache, LoginCodeCacheError};
use async_trait::async_trait;
use betterlite_auth::auth_cache::backend::AuthCacheTier;
use betterlite_auth::auth_cache::{AuthCache, AuthCacheError};
use betterlite_cache::dual_cache::DualCacheError;
use betterlite_error::proxy_exception::ProxyException;
use betterlite_redis::cache_primitives::decode::CachedValue;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_redis::redis_cache::error::RedisCacheError;
use betterlite_redis::redis_cache_admin::RedisAdminError;
use secrecy::{ExposeSecret as _, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;
use std::collections::BTreeMap;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CacheError {
    #[error("cache HTTP error {status}: {detail}")]
    Http {
        status: u16,
        detail: String,
        param: Option<String>,
    },
    #[error("cache request refused")]
    Proxy(Box<ProxyException>),
    #[error("login code has missing or invalid fields")]
    Malformed,
    #[error("login code write failed")]
    Store(#[from] LoginCodeCacheError),
    #[error("login code read failed")]
    Redis(#[from] RedisCacheError),
    #[error("login code deletion failed")]
    Delete(#[from] RedisAdminError),
    #[error("local login code deletion failed")]
    Local(#[from] DualCacheError),
    #[error("login code could not be represented")]
    Json(#[from] serde_json::Error),
    #[error("login code cache serialization failed")]
    Auth(#[from] AuthCacheError),
}

#[derive(Deserialize, Serialize)]
pub struct TokenResponse {
    #[serde(
        serialize_with = "serde_with::As::<serde_with::FromIntoRef<betterlite_server_base::key_fields::values::ExposedSecret>>::serialize"
    )]
    pub token: SecretString,
    pub redirect_url: String,
}

pub enum StoredCode {
    Encoded(SecretString),
    Redis(BTreeMap<String, CachedValue>),
}

impl StoredCode {
    pub fn from_cached<T>(value: &T) -> Result<Option<Self>, CacheError>
    where
        T: Serialize,
    {
        let encoded = serde_json::to_string(value)?;
        let Ok(fields) = serde_json::from_str::<BTreeMap<String, &RawValue>>(&encoded) else {
            return Ok(None);
        };
        if fields.is_empty() {
            return Ok(None);
        }
        Ok(Some(Self::Encoded(SecretString::from(encoded))))
    }

    pub fn fields(&self) -> Result<TokenResponse, CacheError> {
        match self {
            Self::Encoded(encoded) => Ok(serde_json::from_str(encoded.expose_secret())?),
            Self::Redis(fields) => {
                let Some(CachedValue::Text(token)) = fields.get("token") else {
                    return Err(CacheError::Malformed);
                };
                let Some(CachedValue::Text(redirect_url)) = fields.get("redirect_url") else {
                    return Err(CacheError::Malformed);
                };
                Ok(TokenResponse {
                    token: SecretString::from(token.clone()),
                    redirect_url: redirect_url.clone(),
                })
            }
        }
    }
}

#[async_trait]
pub trait ExchangeCache: LoginCodeCache {
    async fn read(&self, key: &str) -> Result<Option<StoredCode>, CacheError>;
    async fn delete(&self, key: &str) -> Result<(), CacheError>;
}

#[async_trait]
impl<T: AuthCacheTier> ExchangeCache for AuthCache<T> {
    async fn read(&self, key: &str) -> Result<Option<StoredCode>, CacheError> {
        self.async_get(key, false)
            .await
            .map_or_else(|| Ok(None), |value| StoredCode::from_cached(&value))
    }
    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        self.tier(key).async_delete(key).await?;
        Ok(())
    }
}

#[async_trait]
impl ExchangeCache for RedisCache {
    async fn read(&self, key: &str) -> Result<Option<StoredCode>, CacheError> {
        match self.async_get_cache(key).await? {
            Some(CachedValue::Object(fields)) if !fields.is_empty() => {
                Ok(Some(StoredCode::Redis(fields)))
            }
            Some(
                CachedValue::Object(_)
                | CachedValue::Null
                | CachedValue::Boolean(_)
                | CachedValue::Number(_)
                | CachedValue::Text(_)
                | CachedValue::Array(_),
            )
            | None => Ok(None),
        }
    }
    async fn delete(&self, key: &str) -> Result<(), CacheError> {
        self.admin.async_delete_cache(key).await?;
        Ok(())
    }
}
