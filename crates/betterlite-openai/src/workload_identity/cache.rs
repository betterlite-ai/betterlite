use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_http::proxy::UpstreamResponse;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use http::HeaderValue;
use http::header::AUTHORIZATION;
use lru::LruCache;
use secrecy::{ExposeSecret as _, SecretString};

use super::auth::{MonotonicClock, WorkloadIdentityAuth};
use super::config::{OpenAiWorkloadIdentityConfig, SdkCapability};
use super::error::WorkloadIdentityError;
use super::transport::WorkloadIdentityTransport;

// functools.lru_cache(maxsize=16)
pub const AUTH_CACHE_ENTRIES: usize = 16;
const PLACEHOLDER: &str = "Bearer workload-identity-auth";

pub struct WorkloadIdentityCredentials<T> {
    auths: Mutex<LruCache<OpenAiWorkloadIdentityConfig, Arc<WorkloadIdentityAuth<T>>>>,
    transport: Arc<T>,
    clock: MonotonicClock,
    sdk: SdkCapability,
}

impl<T: WorkloadIdentityTransport> WorkloadIdentityCredentials<T> {
    pub fn new(transport: Arc<T>, clock: MonotonicClock, sdk: SdkCapability) -> Self {
        let capacity = NonZeroUsize::new(AUTH_CACHE_ENTRIES).unwrap_or(NonZeroUsize::MIN);
        Self {
            auths: Mutex::new(LruCache::new(capacity)),
            transport,
            clock,
            sdk,
        }
    }

    pub fn workload_identity_auth(
        &self,
        config: &OpenAiWorkloadIdentityConfig,
    ) -> Result<Arc<WorkloadIdentityAuth<T>>, WorkloadIdentityError> {
        let cached = self
            .auths
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(config)
            .map(Arc::clone);
        if let Some(auth) = cached {
            return Ok(auth);
        }
        self.sdk.load_workload_identity_auth()?;
        let workload_identity = config.to_sdk_workload_identity(self.sdk)?;
        let built = Arc::new(WorkloadIdentityAuth::new(
            workload_identity,
            Arc::clone(&self.transport),
            Arc::clone(&self.clock),
        ));
        let mut auths = self.auths.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(Arc::clone(auths.get_or_insert(config.clone(), || built)))
    }

    pub async fn send_with_auth_retry<P>(
        &self,
        config: Option<&OpenAiWorkloadIdentityConfig>,
        provider: &P,
        request: OutboundRequest,
    ) -> Result<UpstreamResponse, WorkloadIdentityError>
    where
        P: WorkloadIdentityTransport,
    {
        let authorization = request.headers.get_all(AUTHORIZATION);
        let Some(identity) = config.filter(|_| authorization.iter().eq([PLACEHOLDER])) else {
            return Ok(provider.send_buffered(request).await?);
        };
        let send = async |mut outbound: OutboundRequest, token: &SecretString| {
            let value = format!("Bearer {}", token.expose_secret());
            let mut bearer =
                HeaderValue::try_from(value).map_err(|source| TransportError::InvalidHeader {
                    name: AUTHORIZATION.to_string(),
                    source,
                })?;
            bearer.set_sensitive(true);
            outbound.headers.insert(AUTHORIZATION, bearer);
            provider.send_buffered(outbound).await
        };
        let auth = self.workload_identity_auth(identity)?;
        let token = auth.get_token().await?;
        let response = send(request.clone(), &token).await?;
        if response.status != 401 {
            return Ok(response);
        }
        drop(response);
        auth.invalidate_token(&token);
        let replacement = auth.get_token().await?;
        Ok(send(request, &replacement).await?)
    }
}
