use std::sync::{Arc, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use betterlite_cache::configuration::cache::Cache;
use betterlite_config::sections::settings::JsonValue;
use betterlite_config::sections::settings::coerce_bool::coerce_bool;
use betterlite_config::spend_storage::{
    ENV_MAX_PROMPT_LENGTH, ENV_STORE_PROMPTS, runtime_max_prompt_length, runtime_store_prompts,
};
use betterlite_logging::spend_sanitize::SpendSanitizePolicy;
use betterlite_secret_managers::secret_lookup::live::LiveSecrets;
use betterlite_server_mcp::proxy_config_state::state::ProxyConfigState;
use tokio::sync::{Mutex, Semaphore};
use tokio::time::timeout;
use tokio_util::task::TaskTracker;

use super::secrets::off_runtime;
use crate::shared_ports::cache::ResponseCacheSlot;
use crate::spend::callbacks::ports::EventPolicy;
use crate::state::ServerState;

const PROMPT_LOOKUP_TIMEOUT: Duration = Duration::from_secs(5);

struct LivePolicy {
    max_string_length: i64,
    config: Arc<Mutex<ProxyConfigState>>,
    secrets: LiveSecrets,
    cache: Arc<ResponseCacheSlot>,
    tasks: TaskTracker,
    slots: Arc<Semaphore>,
}

pub(crate) fn event_policy(state: &ServerState, tasks: &TaskTracker) -> Arc<dyn EventPolicy> {
    let shared = &state.shared;
    Arc::new(LivePolicy {
        max_string_length: state
            .config
            .sections
            .spend_storage
            .max_string_length_prompt_in_db,
        config: Arc::clone(&shared.config_sync.live_config),
        secrets: shared.live_secrets.clone(),
        cache: Arc::clone(&shared.response_cache),
        tasks: tasks.clone(),
        slots: Arc::new(Semaphore::new(4)),
    })
}

impl LivePolicy {
    async fn general_setting(&self) -> bool {
        let config = self.config.lock().await;
        match config.general_settings.get("store_prompts_in_spend_logs") {
            Some(JsonValue::Bool(flag)) => *flag,
            Some(value @ JsonValue::String(_)) => {
                coerce_bool(value.clone()) == JsonValue::Bool(true)
            }
            None
            | Some(
                JsonValue::Null | JsonValue::Number(_) | JsonValue::Object(_) | JsonValue::Array(_),
            ) => false,
        }
    }

    async fn store_prompts(&self) -> bool {
        if self.general_setting().await {
            return true;
        }
        let lookup = Arc::clone(&self.secrets.lookup);
        let environment = self.secrets.environment.lock().await;
        // Environment-only lookups need no blocking worker.
        let managed = lookup
            .manager
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some();
        if !managed {
            return runtime_store_prompts(
                false,
                environment.get(ENV_STORE_PROMPTS).map(String::as_str),
            );
        }
        let snapshot = environment.clone();
        drop(environment);
        let result = off_runtime(&self.tasks, &self.slots, move || {
            lookup.get_secret_bool(&snapshot, ENV_STORE_PROMPTS, None)
        })
        .await;
        match result {
            Ok(Ok(value)) => value.unwrap_or(false),
            Ok(Err(error)) => {
                tracing::warn!(%error, "prompt storage setting unavailable");
                false
            }
            Err(error) => {
                tracing::warn!(%error, "prompt storage lookup failed");
                false
            }
        }
    }
}

#[async_trait]
impl EventPolicy for LivePolicy {
    async fn snapshot(&self) -> (SpendSanitizePolicy, Option<Arc<Cache>>) {
        let store_bodies = timeout(PROMPT_LOOKUP_TIMEOUT, self.store_prompts())
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(%error, "prompt storage lookup timed out");
                false
            });
        let environment = self.secrets.environment.lock().await;
        let max_string_length = runtime_max_prompt_length(
            self.max_string_length,
            environment.get(ENV_MAX_PROMPT_LENGTH).map(String::as_str),
        );
        let sanitize = SpendSanitizePolicy {
            store_bodies,
            max_string_length,
        };
        (sanitize, self.cache.get())
    }
}
