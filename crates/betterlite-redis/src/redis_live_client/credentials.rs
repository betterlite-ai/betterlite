use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::future::{BoxFuture, Shared};
use futures_util::stream::unfold;
use futures_util::{FutureExt as _, Stream};
use redis::auth::StreamingCredentialsProvider;
use redis::{BasicAuth, ErrorKind, RedisError, RedisResult};
use secrecy::{ExposeSecret as _, SecretString};
use tokio::runtime::Handle;
use tokio::time::{Instant, sleep};

use super::LiveClientError;
use crate::redis_client_factories::cluster::ClusterClient as ClusterRecord;
use crate::redis_client_factories::fields::ConnectionFields;
use crate::redis_client_factories::url::UrlClient;

pub struct RedisCredentials {
    pub username: Option<String>,
    pub password: SecretString,
}

#[derive(Debug, thiserror::Error)]
pub enum RedisCredentialError {
    #[error("the redis credential source could not fetch a credential")]
    Fetch(#[source] io::Error),
}

pub(crate) trait CredentialNeeds {
    fn needs_source(&self) -> bool;
}

impl CredentialNeeds for ConnectionFields {
    fn needs_source(&self) -> bool {
        self.credential_provider || self.credential_provider_settings.is_some()
    }
}

impl CredentialNeeds for UrlClient {
    fn needs_source(&self) -> bool {
        self.credential_provider || self.credential_provider_settings.is_some()
    }
}

impl CredentialNeeds for ClusterRecord {
    fn needs_source(&self) -> bool {
        self.credential_provider || self.credential_provider_settings.is_some()
    }
}

pub trait RedisCredentialSource: Send + Sync + 'static {
    fn fetch(&self) -> Result<RedisCredentials, RedisCredentialError>;
    fn refresh_after(&self) -> Duration;
}

pub(crate) fn required(
    injected: Option<&SourceProvider>,
    needed: bool,
) -> Result<Option<SourceProvider>, LiveClientError> {
    if !needed {
        return Ok(None);
    }
    injected
        .cloned()
        .map(Some)
        .ok_or(LiveClientError::CredentialSourceMissing)
}

pub(crate) fn fetch(
    injected: Option<&SourceProvider>,
) -> Result<Option<RedisCredentials>, LiveClientError> {
    let Some(provider) = injected else {
        return Ok(None);
    };
    provider
        .source
        .fetch()
        .map(Some)
        .map_err(LiveClientError::Credential)
}

type SharedFetch = Shared<BoxFuture<'static, (RedisResult<Arc<RedisCredentials>>, Instant)>>;

#[derive(Clone)]
pub(crate) struct SourceProvider {
    pub(crate) source: Arc<dyn RedisCredentialSource>,
    current: Arc<Mutex<SharedFetch>>,
}

impl From<Arc<dyn RedisCredentialSource>> for SourceProvider {
    fn from(source: Arc<dyn RedisCredentialSource>) -> Self {
        let current = next_credentials(Arc::clone(&source));
        Self {
            source,
            current: Arc::new(Mutex::new(current)),
        }
    }
}

impl SourceProvider {
    fn current_fetch(&self) -> SharedFetch {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        if current.peek().is_some_and(|(result, fetched)| {
            result.is_err() || fetched.elapsed() >= self.source.refresh_after()
        }) {
            *current = next_credentials(Arc::clone(&self.source));
        }
        current.clone()
    }
}

impl StreamingCredentialsProvider for SourceProvider {
    fn subscribe(&self) -> Pin<Box<dyn Stream<Item = RedisResult<BasicAuth>> + Send + 'static>> {
        // redis-rs subscribes separately for the handshake and for re-authentication.
        let state = (self.clone(), None::<Instant>);
        Box::pin(unfold(state, |(provider, previous)| async move {
            if let Some(last) = previous {
                let interval = provider.source.refresh_after();
                sleep(interval.saturating_sub(last.elapsed())).await;
            }
            let (result, fetched) = provider.current_fetch().await;
            let auth = result.map(|credentials| {
                let username = credentials.username.as_deref().unwrap_or("default");
                BasicAuth::new(
                    username.to_owned(),
                    credentials.password.expose_secret().to_owned(),
                )
            });
            Some((auth, (provider, Some(fetched))))
        }))
    }
}

fn next_credentials(source: Arc<dyn RedisCredentialSource>) -> SharedFetch {
    async move {
        let handle = Handle::current();
        let joined = handle.spawn_blocking(move || source.fetch()).await;
        let result = match joined {
            Ok(Ok(credentials)) => Ok(Arc::new(credentials)),
            Ok(Err(_)) | Err(_) => Err(RedisError::from((
                ErrorKind::AuthenticationFailed,
                "the redis credential source could not fetch a credential",
            ))),
        };
        (result, Instant::now())
    }
    .boxed()
    .shared()
}
