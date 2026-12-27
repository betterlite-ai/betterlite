pub mod containers;
pub mod error;
mod keys;
pub mod passthrough;
mod tests;
pub mod video;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_models::decisions::Json;
use betterlite_models::json_provider_registry::JSONProviderRegistry;
use betterlite_models::provider_defaults_a::policies::ProviderPolicies;
use betterlite_models::provider_defaults_b::globals::GlobalCredentials;
use betterlite_models::resolution::ResolutionContext;
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_router::catalog_updates::admission::admit_provider;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router_ports::proxy_router::parts::RouterParts;
use indexmap::IndexMap;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use serde::Serialize;
use tokio::task::JoinSet;

use self::error::UserRouterError;
use self::keys::{REDIS_ARGUMENTS, ROUTER_ARGUMENTS};
use crate::app::inference::router_calls::{RouterCalls, calls_over};
use crate::app::inference::router_completion::{RouterSeam, assemble_completion};
use crate::health_access_and_connections::credential_scope::reject_os_environ_references;
use crate::proxy_router::handle::RouterHandle;
use crate::routes::chat::streaming::ChatCalls;
use crate::routing::io_token_limits::Runtime as RoutingRuntime;
use crate::routing::routing_value_store::wall_clock;
use crate::server::chat_setup::chat_executor_over;
use crate::server::chat_setup::legacy_providers::LegacyProviders;
use crate::server::shared_state::CACHE_MAX_SIZE_PER_ITEM_KIB;
use crate::state::ServerState;

// the proxy whose process-wide parts a user router shares; nothing a build makes is stored back into it
pub struct UserRouterSource {
    pub state: Arc<ServerState>,
}

// the per-request Router and its calls, which drop with the caller's last handle as user_router.discard() ends them
pub struct UserRouter {
    pub router: Arc<RouterHandle>,
    pub calls: Arc<RouterCalls>,
}

// the kept arguments as one config document: model_list where config.yaml has it, the rest as its router_settings
#[derive(Serialize)]
struct UserDocument {
    #[serde(skip_serializing_if = "Option::is_none")]
    model_list: Option<Json>,
    router_settings: IndexMap<String, Json>,
}

// the user's Config with the deployments resolved by the same startup step as the proxy's
struct LoadedConfig {
    config: Config,
    cache_responses: bool,
    executor: ChatExecutor,
    cache: Arc<DualCache<LocalMemoryOps>>,
}

impl UserRouterSource {
    // _route_user_config_request's litellm.Router(**filtered_config)
    pub async fn build(&self, user_config: Json) -> Result<UserRouter, UserConfigRefusal> {
        let environment = self.state.shared.environment.clone();
        let model_cost = Arc::clone(&self.state.shared.model_cost);
        let mut blocking = JoinSet::new();
        // ConfigLoader joins its own load thread and chat_executor_over reads certificate files
        blocking.spawn_blocking(move || prepare(&environment, user_config, model_cost));
        let answer = blocking
            .join_next()
            .await
            .ok_or(UserRouterError::Unanswered)?;
        let loaded = answer.map_err(|source| UserRouterError::Join(Box::new(source)))??;
        assemble(&self.state, loaded).map_err(UserConfigRefusal::from)
    }
}

// the router, ChatCalls and routing Runtime of the user's own Config, so no counter, cooldown or client is the proxy's
fn assemble(state: &Arc<ServerState>, loaded: LoadedConfig) -> Result<UserRouter, UserRouterError> {
    let shared = &state.shared;
    // cache_responses only switches on a response cache the proxy already holds, never installs one
    let cache_enabled = loaded.cache_responses && shared.response_cache.get().is_some();
    let construction = RouterConstruction::read(&shared.secrets, &shared.environment);
    reject_invalid_deployments(state, &loaded.config, &construction)?;
    let router = Arc::new(RouterHandle::default());
    router
        .install_from_config(&loaded.config, cache_enabled, construction)
        .map_err(|source| UserRouterError::Router(Box::new(source)))?;
    let mut chat_calls = ChatCalls::new(&loaded.config, Arc::new(loaded.executor), state)
        .map_err(|source| UserRouterError::ChatCalls(Box::new(source)))?;
    // the proxy's legacy flags are keyed by config.yaml's model ids, which a user row may carry as its own
    chat_calls.legacy = Arc::new(LegacyProviders::default());
    // load refused every Redis argument, so its stores are local, and nothing calls its start
    let runtime = RoutingRuntime::new(&loaded.config, Arc::clone(&router))
        .map_err(|source| UserRouterError::Runtime(Box::new(source)))?;
    let seam = RouterSeam {
        router: Arc::clone(&router),
        config: &loaded.config,
        runtime: Some(&runtime),
        calls: Arc::new(chat_calls),
        cache: loaded.cache,
        budgets: false,
    };
    // its checks stay off litellm.callbacks: LiteLLM keeps the first logger of each check class there, so a later router's never logs
    let completion = assemble_completion(state, &seam)
        .map_err(|source| UserRouterError::Completion(Box::new(source)))?
        .assembled;
    let calls = calls_over(state, &seam, completion)
        .map_err(|source| UserRouterError::Calls(Box::new(source)))?;
    Ok(UserRouter {
        router,
        calls: Arc::new(calls),
    })
}

// LiteLLM's Router(...) builds every deployment unless ignore_invalid_deployments is set, while ProxyRouter::build always skips an invalid row
fn reject_invalid_deployments(
    state: &Arc<ServerState>,
    config: &Config,
    construction: &RouterConstruction,
) -> Result<(), UserRouterError> {
    if config
        .sections
        .deployment_identity
        .ignore_invalid_deployments
    {
        return Ok(());
    }
    let snapshot = state.shared.model_cost.load();
    let mut parts = RouterParts::from_config(config, false, construction.clone());
    restore_declared_providers(&mut parts, config);
    let known_model_names: BTreeSet<String> = parts
        .entries
        .iter()
        .map(|entry| entry.model_name.clone())
        .collect();
    let custom_providers: BTreeSet<String> = BTreeSet::new();
    let resolution = ResolutionContext {
        catalog: snapshot.catalog.as_ref(),
        known_model_names: &known_model_names,
        custom_providers: &custom_providers,
        environment: &construction.variables,
        registry: JSONProviderRegistry::load(),
        policies: ProviderPolicies::default(),
        globals: GlobalCredentials::default(),
    };
    admit_entries(&mut parts, &resolution)
}

fn restore_declared_providers(parts: &mut RouterParts, config: &Config) {
    // RouterParts::from_config drops custom_llm_provider, which its own provider section keeps by model_list position
    for (entry, declared) in parts
        .entries
        .iter_mut()
        .zip(&config.sections.provider_resolution.deployments)
    {
        if let Some(provider) = declared {
            entry.litellm_params.insert(
                String::from("custom_llm_provider"),
                Json::Text(provider.clone()),
            );
        }
    }
}

fn admit_entries(
    parts: &mut RouterParts,
    resolution: &ResolutionContext<'_>,
) -> Result<(), UserRouterError> {
    for entry in parts.entries.drain(..) {
        // admission reads the model, provider and base only, so its placeholder id never reaches the catalog
        let spec = DeploymentSpec::new(
            entry.model_name,
            entry.litellm_params,
            entry.model_info,
            entry.extra,
            String::new,
        )?;
        admit_provider(&spec, resolution)?;
    }
    Ok(())
}

fn prepare(
    environment: &BTreeMap<String, String>,
    user_config: Json,
    model_cost: Arc<CatalogStore>,
) -> Result<LoadedConfig, UserRouterError> {
    let (config, cache_responses) = load(environment, user_config)?;
    let random = StdRng::try_from_rng(&mut SysRng)?;
    let executor = chat_executor_over(&config, environment, random, model_cost)
        .map_err(|source| UserRouterError::Executor(Box::new(source)))?;
    let memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock())
        .map_err(|source| UserRouterError::Cache(Box::new(source)))?;
    // Router.__init__'s own DualCache over a fresh InMemoryCache, with no Redis since load refused every Redis argument
    let settings = DualCacheSettings::from_environment(environment);
    Ok(LoadedConfig {
        config,
        cache_responses,
        executor,
        cache: Arc::new(DualCache::new(Arc::new(memory), None, settings)),
    })
}

// get_valid_args' filter, then the refusals a request-supplied Router argument earns before anything reads it
fn load(
    environment: &BTreeMap<String, String>,
    user_config: Json,
) -> Result<(Config, bool), UserRouterError> {
    let Json::Object(fields) = user_config else {
        return Err(UserRouterError::NotObject);
    };
    let mut kept: IndexMap<String, Json> = fields
        .into_iter()
        .filter(|(key, _value)| ROUTER_ARGUMENTS.contains(&key.as_str()))
        .collect();
    // the loader resolves os.environ/ values, so the scan runs before it reads anything
    reject_os_environ_references(&kept)?;
    let redis = REDIS_ARGUMENTS
        .into_iter()
        .find(|key| kept.get(*key).is_some_and(|value| *value != Json::Null));
    if let Some(key) = redis {
        return Err(UserRouterError::Redis { key });
    }
    // a null Redis argument is its default, and routing_state_store would read a kept one as the router's Redis
    for key in REDIS_ARGUMENTS {
        kept.shift_remove(key);
    }
    let cache_responses = cache_flag(kept.shift_remove("cache_responses").as_ref())?;
    let document = UserDocument {
        model_list: kept.shift_remove("model_list"),
        router_settings: kept,
    };
    let source = serde_json::to_string(&document).map_err(UserRouterError::Encode)?;
    let loader = ConfigLoader {
        lookup: environment.clone(),
    };
    let config = loader
        .load(&source)
        .map_err(|error| UserRouterError::Load(Box::new(error)))?;
    Ok((config, cache_responses))
}

// absent or null is Router.__init__'s False; any other type names the field, as docs/compatibility.md says
const fn cache_flag(value: Option<&Json>) -> Result<bool, UserRouterError> {
    match value {
        None | Some(Json::Null) => Ok(false),
        Some(Json::Bool(flag)) => Ok(*flag),
        Some(Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(UserRouterError::CacheResponses)
        }
    }
}
