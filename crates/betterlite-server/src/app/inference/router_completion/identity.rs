pub(super) mod catalog;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::tls::TlsPolicyError;
use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::pool::PoolError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::text_completion_execution::CompletionExecutor;
use betterlite_provider::provider::Provider;
use betterlite_redact::secret::Redactor;
use betterlite_router::deployment_identity::params::litellm_params;
use betterlite_router::deployment_identity::stable_id::{generate_model_id, generated_ids};
use betterlite_router::model_catalog_lookup::fields::text;
use rand::SeedableRng as _;
use thiserror::Error;
use tokio::task::{JoinError, JoinSet};

use super::chat_target::ChatTarget;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::chat_setup::legacy_providers::{Configured, LegacyProviders};

#[derive(Clone)]
pub(super) struct StartupRow {
    pub(super) index: usize,
    db_model: bool,
    group: String,
    model: String,
    fingerprint: String,
}

// Timeout settings follow file positions, even when the router filters the catalog.
pub(super) fn startup_ids(config: &Config) -> BTreeMap<String, Vec<StartupRow>> {
    let declarations = &config.sections.deployment_construction.deployments;
    config
        .model_list
        .iter()
        .zip(generated_ids(config).iter())
        .enumerate()
        .filter_map(|(index, (row, generated))| {
            let id = row.model_info.id.as_ref().or(generated.as_ref())?;
            let db_model = declarations
                .get(index)
                .is_some_and(|entry| entry.db_model == Some(true));
            let source = &config.sections.deployment_identity;
            let raw = source.loaded_params(&config.document, index)?;
            let params = litellm_params(&raw).ok()?;
            let group = row.model_name.clone();
            let model = text(&params, "model")?.to_owned();
            let fingerprint = generate_model_id(&group, &params);
            let startup = StartupRow {
                index,
                db_model,
                group,
                model,
                fingerprint,
            };
            Some((id.clone(), startup))
        })
        .fold(BTreeMap::new(), |mut rows, (id, row)| {
            rows.entry(id).or_default().push(row);
            rows
        })
}

// TimedClients stamps this on each attempt before the caller's parameters replace deployment values.
pub(super) const STARTUP_INDEX: &str = "_betterlite_startup_index";

fn position(request: &JsonObject) -> Option<usize> {
    let Json::Number(index) = request.get(STARTUP_INDEX)? else {
        return None;
    };
    usize::try_from(index.as_u64()?).ok()
}

pub(super) fn selected_startup<'rows>(
    rows: &'rows [ChatDeployment],
    id: &str,
    request: &JsonObject,
) -> Option<&'rows ChatDeployment> {
    if request.contains_key(STARTUP_INDEX) {
        return rows
            .get(position(request)?)
            .filter(|row| row.model_id == id);
    }
    // The cache picker and direct SDK calls have no router selection.
    rows.iter().find(|row| row.model_id == id)
}

#[derive(Debug, Error)]
pub(super) enum TlsOverride {
    #[error("invalid TLS policy: {0}")]
    Policy(#[from] Arc<TlsPolicyError>),
    #[error("could not initialize the TLS client: {0}")]
    Client(#[from] PoolError),
    #[error("TLS client initialization failed: {0}")]
    Task(#[from] JoinError),
    #[error("TLS client unavailable")]
    Missing,
}

impl ChatTarget {
    pub(super) async fn attempt_calls(
        &self,
        deployment: &ChatDeployment,
        request: &JsonObject,
    ) -> Result<Arc<ChatCalls>, TlsOverride> {
        let id = &deployment.model_id;
        let shared = &self.client.calls;
        if !request.contains_key(STARTUP_INDEX) {
            return Ok(Arc::clone(shared));
        }
        let index = position(request);
        let root = &shared.executor.client;
        let configured = root.deployments.get(id);
        let verification = index.and_then(|row| *self.rows.verification.get(row)?);
        let changed = if let Some(Json::Bool(value)) = request.get("ssl_verify") {
            (Some(*value) != verification).then_some(*value)
        } else {
            None
        };
        let (legacy, key) = provider_settings(shared, deployment, request, index);
        let variant = index.and_then(|row| configured?.deployments.get(&row.to_string()));
        if index.is_some()
            && variant.is_none()
            && changed.is_none()
            && legacy.is_none()
            && key.is_none()
            && !request.contains_key("mock_timeout")
            && !root.network_mock
        {
            return Ok(Arc::clone(shared));
        }
        let client = if let Some(flag) = changed {
            self.override_client(root, flag).await?
        } else if let Some(client) = index.and(variant.or(configured)) {
            client.clone()
        } else {
            let mut default_client = root.clone();
            default_client.deployments = Arc::default();
            default_client
        };
        let mock = self.selected_mock(key.as_ref().unwrap_or(id), index);
        Ok(Arc::new(isolated(shared, client, mock, legacy, key)))
    }

    fn selected_mock(&self, id: &str, index: Option<usize>) -> MockSettings {
        let mut mock = MockSettings {
            usage: self.rows.mocks.usage,
            permission: self.client.calls.executor.mock.permission,
            responses: BTreeMap::new(),
            mock_timeouts: BTreeSet::new(),
        };
        if let Some(Some(answer)) = index.and_then(|row| self.rows.mocks.deployments.get(row)) {
            mock.responses.insert(id.to_owned(), answer.clone());
        }
        mock
    }

    async fn override_client(
        &self,
        root: &ProxiedClient,
        flag: bool,
    ) -> Result<ProxiedClient, TlsOverride> {
        if root.network_mock {
            return Ok(root.clone());
        }
        let [off, on] = &self.rows.overrides;
        let tls = if flag { on } else { off }.clone()?;
        let policy = Arc::clone(&root.policy);
        let pool = Arc::clone(&self.rows.pool);
        let mut blocking = JoinSet::new();
        // Keep the permit until the certificate read finishes, even if the request times out.
        let permit = Arc::clone(&self.rows.tls_lock).lock_owned().await;
        blocking.spawn_blocking(move || {
            let result = pool.client(&tls, &policy);
            drop(permit);
            result
        });
        let result = blocking.join_next().await.ok_or(TlsOverride::Missing)??;
        result.map_err(TlsOverride::Client)
    }
}

fn provider_settings(
    shared: &ChatCalls,
    row: &ChatDeployment,
    request: &JsonObject,
    index: Option<usize>,
) -> (Option<LegacyProviders>, Option<String>) {
    let provider = Provider::from_deployment(row, &shared.azure);
    if matches!(provider, Ok(Provider::BedrockChat(_))) {
        let position = index.filter(|_| shared.owns_bedrock);
        let aws = shared.anthropic.bedrock.as_ref();
        let key = position.map_or_else(|| aws?.ids.last(), |slot| aws?.ids.get(slot));
        return (None, key.cloned());
    }
    let Ok(Provider::Legacy(_)) = provider else {
        return (None, None);
    };
    let present = |name| text(request, name).is_some_and(|value| !value.is_empty());
    let flags = Configured {
        base: present("api_base"),
        key: present("api_key"),
    };
    let legacy = LegacyProviders {
        handlers: Vec::new(),
        settings: Arc::clone(&shared.legacy.settings),
        configured: BTreeMap::from([(row.model_id.clone(), flags)]),
    };
    (Some(legacy), None)
}

fn isolated(
    shared: &ChatCalls,
    client: ProxiedClient,
    mock: MockSettings,
    legacy: Option<LegacyProviders>,
    bedrock_key: Option<String>,
) -> ChatCalls {
    let source = &shared.executor;
    let rng = &source.random;
    let random = rng.lock().unwrap_or_else(PoisonError::into_inner).fork();
    let completion = CompletionExecutor::new(client.clone(), Arc::clone(&source.model_cost));
    let executor = ChatExecutor {
        client,
        mock,
        deployments: Vec::new(),
        random: Mutex::new(random),
        model_cost: Arc::clone(&source.model_cost),
        catalog: source.catalog.clone(),
        redactor: Redactor::clone(&source.redactor),
        clock: source.clock,
        next_id: source.next_id,
        mock_chat: source.mock_chat,
        mock_embedding: source.mock_embedding,
        vertex_chat: source.vertex_chat.as_ref().map(Arc::clone),
        vertex_dispatch_settings: source.vertex_dispatch_settings.clone(),
    };
    ChatCalls {
        executor: Arc::new(executor),
        completion,
        counter: Arc::clone(&shared.counter),
        anthropic: Arc::clone(&shared.anthropic),
        owns_bedrock: shared.owns_bedrock,
        bedrock_key,
        regional: Arc::clone(&shared.regional),
        self_hosted: Arc::clone(&shared.self_hosted),
        subscription: Arc::clone(&shared.subscription),
        azure: Arc::clone(&shared.azure),
        legacy: legacy.map_or_else(|| Arc::clone(&shared.legacy), Arc::new),
        system_messages_first: shared.system_messages_first,
    }
}
