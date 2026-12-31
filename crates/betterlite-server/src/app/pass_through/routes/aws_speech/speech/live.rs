use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_bedrock::signing::executor::AWS_SIGNING_MAX_THREADS;
use betterlite_config::sections::settings::JsonValue;
use betterlite_server_passthrough::passthrough_speech_routes::ports::{
    SpeechSecretError, SpeechSecrets, SpeechSettings, TRANSCRIBE_MEDIA_BUCKETS,
};
use secrecy::SecretString;
use tokio::sync::Semaphore;
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use crate::pass_through_credentials::PassthroughEndpointRouter;
use crate::pass_through_credentials::shared::SharedEndpointRouter;
use crate::state::ServerState;

// a secret manager read runs on the blocking pool, and a stuck one must not hold the request
pub const SECRET_WAIT: Duration = Duration::from_secs(10);

// the general_settings store the reload and the database sync publish into, read per request
pub struct LiveSettings {
    pub server: Arc<ServerState>,
}

impl SpeechSettings for LiveSettings {
    fn transcribe_media_buckets(&self) -> Option<JsonValue> {
        self.server
            .shared
            .config_sync
            .policy
            .general()
            .get(TRANSCRIBE_MEDIA_BUCKETS)
            .cloned()
    }
}

// the two reads the speech routes make, owned so they move onto a tracked task
#[derive(Debug, Clone, Copy)]
enum SecretRead {
    Setting(&'static str),
    ProviderKey(&'static str),
}

impl SecretRead {
    async fn read(
        self,
        secrets: &dyn SpeechSecrets,
    ) -> Result<Option<SecretString>, SpeechSecretError> {
        match self {
            Self::Setting(name) => secrets.secret_str(name).await,
            Self::ProviderKey(provider) => secrets.provider_key(provider).await,
        }
    }
}

// LiveRegions' bound on the speech reads: one slot per read, held by its tracked task until the manager answers
pub struct BoundedSecrets {
    pub inner: Arc<dyn SpeechSecrets>,
    pub tasks: TaskTracker,
    pub slots: Arc<Semaphore>,
}

impl BoundedSecrets {
    // the credential router's own reads, on the mount's tracker with run_aws_signing's capacity
    #[must_use]
    pub fn over(router: Arc<RwLock<PassthroughEndpointRouter>>, tasks: TaskTracker) -> Self {
        let secrets = router
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .secrets
            .clone();
        Self {
            inner: Arc::new(SharedEndpointRouter { router, secrets }),
            tasks,
            slots: Arc::new(Semaphore::new(AWS_SIGNING_MAX_THREADS)),
        }
    }

    async fn bounded(&self, wanted: SecretRead) -> Result<Option<SecretString>, SpeechSecretError> {
        let inner = Arc::clone(&self.inner);
        let slots = Arc::clone(&self.slots);
        let tasks = self.tasks.clone();
        let admitted = async move {
            let slot = slots
                .acquire_owned()
                .await
                .map_err(|_closed| SpeechSecretError::Unfinished)?;
            // a request that stops waiting leaves the task running, so its slot stays taken until the read returns
            let job = tasks.spawn(async move {
                let answer = wanted.read(inner.as_ref()).await;
                drop(slot);
                answer
            });
            job.await.map_err(|error| {
                tracing::warn!(%error, ?wanted, "the speech secret lookup task failed");
                SpeechSecretError::Unfinished
            })?
        };
        timeout(SECRET_WAIT, admitted)
            .await
            .unwrap_or_else(|_elapsed| {
                tracing::warn!(?wanted, "the speech secret lookup timed out");
                Err(SpeechSecretError::Unfinished)
            })
    }
}

#[async_trait]
impl SpeechSecrets for BoundedSecrets {
    async fn secret_str(
        &self,
        name: &'static str,
    ) -> Result<Option<SecretString>, SpeechSecretError> {
        self.bounded(SecretRead::Setting(name)).await
    }

    async fn provider_key(
        &self,
        provider: &'static str,
    ) -> Result<Option<SecretString>, SpeechSecretError> {
        self.bounded(SecretRead::ProviderKey(provider)).await
    }
}
