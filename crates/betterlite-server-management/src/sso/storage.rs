use crate::sso_identity_bridge::warnings::RetentionCheck;
use crate::sso_pkce::verifier_cache::{CacheRead, PkceCacheKind, VerifierCache};
use crate::sso_return_targets::login_code::{CacheWriteError, LoginCode, LoginCodeCache};
use async_trait::async_trait;
use betterlite_auth::sso_mappings::repository::SsoSettingsRows;
use betterlite_db::auxiliary_repository::repository::TableError;
use std::future::Future;
use std::sync::Arc;
use tokio::sync::OnceCell;

// The mapping loaders read the same row twice. A concurrent update must not split role and team policy.
pub(super) struct Mappings {
    pub(super) rows: Option<Arc<dyn SsoSettingsRows>>,
    pub(super) value: OnceCell<Option<String>>,
}

#[async_trait]
impl SsoSettingsRows for Mappings {
    async fn stored_sso_settings(&self) -> Result<Option<String>, TableError> {
        let Some(rows) = &self.rows else {
            return Ok(None);
        };
        let value = self
            .value
            .get_or_init(|| async {
                rows.stored_sso_settings().await.unwrap_or_else(|_error| {
                    tracing::debug!("SSO mappings unavailable for this exchange");
                    None
                })
            })
            .await;
        Ok(value.clone())
    }
}

// B1615 owns its caches by value. Share the same instances used for the login entry's verifier writes.
#[async_trait]
impl<T: VerifierCache> VerifierCache for Arc<T> {
    fn kind(&self) -> PkceCacheKind {
        self.as_ref().kind()
    }
    async fn read(&self, cache_key: &str) -> CacheRead {
        self.as_ref().read(cache_key).await
    }
    async fn delete(&self, cache_key: &str) {
        self.as_ref().delete(cache_key).await;
    }
}

#[async_trait]
impl<T: LoginCodeCache> LoginCodeCache for Arc<T> {
    async fn store_login_code(
        &self,
        cache_key: &str,
        code: &LoginCode<'_>,
        ttl_seconds: f64,
    ) -> Result<(), CacheWriteError> {
        self.as_ref()
            .store_login_code(cache_key, code, ttl_seconds)
            .await
    }
}

impl<T: RetentionCheck + Sync + Send> RetentionCheck for Arc<T> {
    type Error = T::Error;
    fn retention_enabled(&self) -> impl Future<Output = Result<bool, Self::Error>> + Send {
        self.as_ref().retention_enabled()
    }
}
