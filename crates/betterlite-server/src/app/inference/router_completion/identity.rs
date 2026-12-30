pub(super) mod catalog;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, PoisonError};

use betterlite_config::types::Config;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::proxy::pool::PoolError;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::ptu_pricing::zeroed::{PtuZero, zeroed_ptu_pricing};
use betterlite_models::ptu_pricing::{PtuInstantSource, PtuModelInfo};
use betterlite_models::resolution::{ResolutionRequest, resolve};
use betterlite_models::tiered_pricing::Scalar;
use betterlite_openai::chat::MockSettings;
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::text_completion_execution::CompletionExecutor;
use betterlite_provider::provider::Provider;
use betterlite_redact::secret::Redactor;
use betterlite_router::deployment_identity::params::litellm_params;
use betterlite_router::deployment_identity::stable_id::generated_ids;
use betterlite_router::model_catalog_lookup::fields::text;
use betterlite_server_management::model_ptu_pricing::zeroed::write_ptu_pricing;
use chrono::{DateTime, Utc};
use rand::SeedableRng as _;
use serde_json::Number;
use tokio::sync::Mutex as AsyncMutex;

use super::chat_target::{ChatTarget, TlsOverride};
use crate::proxy_router::handle::chat_params;
use crate::routes::chat::streaming::ChatCalls;
use crate::server::chat_setup::legacy_providers::{Configured, LegacyProviders};

#[derive(Clone, Copy)]
pub(super) struct StartupRow {
    pub(super) index: usize,
}

// Timeout settings follow file positions, even when the router filters the catalog.
pub(super) fn startup_ids(config: &Config) -> BTreeMap<String, StartupRow> {
    let declarations = &config.sections.deployment_construction.deployments;
    let mut ids = BTreeMap::new();
    let fallback_ids = generated_ids(config);
    let rows = config.model_list.iter().zip(fallback_ids.iter());
    for (index, (row, generated)) in rows.enumerate() {
        let identity = row.model_info.id.as_ref().or(generated.as_ref());
        let db_model = declarations.get(index).and_then(|entry| entry.db_model) == Some(true);
        let (Some(id), Some(loaded)) = (identity, chat_params(config, index)) else {
            continue;
        };
        // The router reads the PTU flag only once built, so a reservation keeps both fingerprints and takes no other row's.
        let priced = ptu_priced(config, index, loaded.clone());
        let reserved = priced.is_some();
        let group = &row.model_name;
        for raw in [Some(loaded), priced].into_iter().flatten() {
            let params = litellm_params(&raw).ok();
            let hashed = params.and_then(|found| catalog::row_key((id, db_model), group, &found));
            if let Some(key) = hashed.filter(|taken| !reserved || !ids.contains_key(taken)) {
                ids.insert(key, StartupRow { index });
            }
        }
    }
    ids
}

// _create_deployment merges an enabled file reservation's zeroed rates, written as the float 0.0, before LiteLLM_Params.
fn ptu_priced(config: &Config, index: usize, mut loaded: JsonObject) -> Option<JsonObject> {
    let sections = &config.sections;
    let listed = sections.deployment_construction.deployments.get(index);
    let declared = listed.filter(|entry| entry.db_model != Some(true))?;
    let owner = sections.model_info_v1.deployments.get(index)?;
    let team = owner.team_id.clone().map(Scalar::Text);
    let count = declared.ptu_count.map(Number::from).map(Scalar::Number);
    let hourly = declared.cost_per_ptu_per_hour;
    let cost = hourly.and_then(|price| price.to_string().parse().ok().map(Scalar::Number));
    let instant = |at: DateTime<Utc>| PtuInstantSource::DateTime(at.fixed_offset());
    let terms = PtuModelInfo {
        ptu_count: count.as_ref(),
        cost_per_ptu_per_hour: cost.as_ref(),
        team_id: team.as_ref(),
        ptu_effective_from: declared.ptu_effective_from.map(instant),
        ptu_effective_to: declared.ptu_effective_to.map(instant),
    };
    let mut pricing = zeroed_ptu_pricing(&terms, &loaded.keys().cloned().collect(), true)?;
    for zero in pricing.entries.values_mut() {
        match zero {
            PtuZero::Rate(rate) => rate.rescale(1),
            PtuZero::EmptyTiers => {}
            PtuZero::SearchContext(table) => table
                .search_context_size_low
                .iter_mut()
                .chain(&mut table.search_context_size_medium)
                .chain(&mut table.search_context_size_high)
                .for_each(|rate| rate.rescale(1)),
        }
    }
    write_ptu_pricing(&pricing, &mut loaded).ok()?;
    Some(loaded)
}

// A live database row can replace a file row, but a file row can itself declare db_model.
pub(super) fn startup_row<'rows>(
    startup: &'rows BTreeMap<String, StartupRow>,
    info: &JsonObject,
    group: &str,
    params: &JsonObject,
) -> Option<(&'rows str, StartupRow)> {
    let db_model = matches!(info.get("db_model"), Some(Json::Bool(true)));
    let key = catalog::row_key((text(info, "id")?, db_model), group, params)?;
    let (stored, row) = startup.get_key_value(&key)?;
    Some((stored, *row))
}

pub(super) const STARTUP_INDEX: &str = "_betterlite_startup_index";
pub(super) static TLS_INITIALIZATION: AsyncMutex<()> = AsyncMutex::const_new(());

pub(super) fn position(request: &JsonObject) -> Option<usize> {
    let Json::Number(index) = request.get(STARTUP_INDEX)? else {
        return None;
    };
    usize::try_from(index.as_u64()?).ok()
}

impl ChatTarget {
    // get_llm_provider can rename the provider (claude-2 to anthropic_text) and strip a model prefix (cohere/x to x); only a rename copies the kwargs.
    pub(super) fn renamed(&self, kw: &JsonObject, name: &mut Option<String>) -> Option<JsonObject> {
        let asked = ResolutionRequest {
            model: text(kw, "model").unwrap_or_default(),
            custom_llm_provider: text(kw, "custom_llm_provider"),
            api_base: None,
            api_key: None,
        };
        if let Some(literal) = asked.custom_llm_provider
            && let Ok(resolved) = self.rows.with_context(|context| resolve(&asked, context))
        {
            let slug = resolved.provider.slug();
            let qualified = format!("{slug}/{}", resolved.model);
            if ![qualified.as_str(), resolved.model.as_str()].contains(&asked.model) {
                *name = Some(resolved.model.clone());
            }
            if slug != literal {
                let mut renamed = kw.clone();
                let provider = Json::Text(slug.to_owned());
                renamed.insert("custom_llm_provider".to_owned(), provider);
                return Some(renamed);
            }
        }
        None
    }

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
        let configured = index.and(root.deployments.get(id));
        let verification = index.and_then(|row| *self.rows.verification.get(row)?);
        let changed = if let Some(Json::Bool(value)) = request.get("ssl_verify") {
            (Some(*value) != verification).then_some(*value)
        } else {
            None
        };
        let (legacy, key) = provider_settings(shared, deployment, request, index);
        let variant = index.and_then(|row| configured?.deployments.get(&row.to_string()));
        let unique = index.is_some() && variant.is_none() && !root.network_mock;
        let overrides = changed.is_some() || legacy.is_some() || key.is_some();
        if unique && !overrides && !request.contains_key("mock_timeout") {
            return Ok(Arc::clone(shared));
        }
        let client = self.attempt_client(variant.or(configured), changed).await?;
        let mock = self.selected_mock(key.as_ref().unwrap_or(id), index);
        Ok(Arc::new(isolated(shared, client, mock, legacy, key)))
    }

    fn selected_mock(&self, id: &str, index: Option<usize>) -> MockSettings {
        let answer = index.and_then(|row| self.rows.mocks.deployments.get(row)?.as_ref());
        let response = answer.map(|mock| (id.to_owned(), mock.clone()));
        MockSettings {
            responses: response.into_iter().collect(),
            mock_timeouts: BTreeSet::new(),
            usage: self.rows.mocks.usage,
            permission: self.client.calls.executor.mock.permission,
        }
    }

    async fn attempt_client(
        &self,
        configured: Option<&ProxiedClient>,
        changed: Option<bool>,
    ) -> Result<ProxiedClient, TlsOverride> {
        let root = &self.client.calls.executor.client;
        let Some(flag) = changed else {
            return Ok(configured.cloned().unwrap_or_else(|| ProxiedClient {
                deployments: Arc::default(),
                ..root.clone()
            }));
        };
        if root.network_mock {
            return Ok(root.clone());
        }
        let [off, on] = &self.rows.overrides;
        let tls = if flag { on } else { off }.clone()?;
        let policy = Arc::clone(&root.policy);
        let pool = Arc::clone(&self.rows.pool);
        let permit = TLS_INITIALIZATION.lock().await;
        // The media transport belongs to Shared even when the user router owns a short-lived executor.
        let media = self.client.calls.anthropic.bedrock.as_ref();
        let tracker = &media.map_or(root, |runtime| &runtime.remote.client).tracker;
        let scheduling = tracker.token();
        if tracker.is_closed() {
            return Err(TlsOverride::Client(PoolError::Closed));
        }
        let job = tracker.spawn_blocking(move || {
            let _permit = permit;
            pool.client(&tls, &policy)
        });
        drop(scheduling);
        job.await?.map_err(TlsOverride::Client)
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
