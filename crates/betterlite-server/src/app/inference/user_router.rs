mod admission;
pub mod containers;
pub mod error;
mod keys;
pub mod passthrough;
mod rerank;
mod tests;
pub mod video;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_auth::request_body_safety::banned::URL_DESTINATION_FIELDS;
use betterlite_auth::request_body_safety::destination;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_cache::dual_cache::{DualCache, DualCacheSettings};
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_core::api::request_destination::RequestData;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_models::source::CatalogStore;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_router::search_tool_routing::entry::{SearchToolEntry, search_tools_from_value};
use betterlite_router_ports::proxy_router::router::ProxyRouter;
use rand::SeedableRng as _;
use rand::rngs::{StdRng, SysRng};
use tokio::task::JoinSet;

use self::admission::{load_config, router_parts};
use self::error::UserRouterError;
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

// the user's Config with the deployments resolved by the same startup step as the proxy's
struct LoadedConfig {
    config: Config,
    router_config: Option<Config>,
    cache_responses: bool,
    search_tools: Vec<SearchToolEntry>,
    executor: ChatExecutor,
    cache: Arc<DualCache<LocalMemoryOps>>,
    construction: RouterConstruction,
}

// route_request checks for either credential key before consuming user_config.
pub(crate) fn take_user_config(data: &mut RequestData) -> Option<Json> {
    if data.contains_key("api_key") || data.contains_key("api_base") {
        return None;
    }
    data.shift_remove("user_config")
}

const FALLBACK_FIELDS: [&str; 4] = [
    "fallbacks",
    "default_fallbacks",
    "context_window_fallbacks",
    "content_policy_fallbacks",
];

fn check_field(name: &str, value: &Json) -> Result<(), UserConfigRefusal> {
    if URL_DESTINATION_FIELDS.contains(&name)
        || (matches!(name, "model" | "file_id")
            && matches!(value, Json::Text(text) if destination::reject(text).is_err()))
    {
        return Err(UserConfigRefusal::Invalid {
            message: format!("user_config cannot set a destination through {name}"),
            param: Some(name.to_owned()),
        });
    }
    if FALLBACK_FIELDS.contains(&name) {
        check_fallbacks(value)
    } else {
        check_destinations(value)
    }
}

// In a fallback chain, a map of lists names groups, even if a group is named api_base.
fn check_fallbacks(value: &Json) -> Result<(), UserConfigRefusal> {
    match value {
        Json::List(items) => items.iter().try_for_each(check_fallbacks),
        Json::Object(groups) if groups.values().all(|item| matches!(item, Json::List(_))) => {
            groups.values().try_for_each(check_fallbacks)
        }
        Json::Text(_) => check_field("model", value),
        Json::Object(_) => check_destinations(value),
        Json::Null | Json::Bool(_) | Json::Number(_) => Ok(()),
    }
}

// These routes use the proxy's provider credentials, so reject client destinations before building any calls.
fn check_destinations(value: &Json) -> Result<(), UserConfigRefusal> {
    match value {
        Json::List(items) => items.iter().try_for_each(check_destinations),
        Json::Object(fields) => fields
            .iter()
            .try_for_each(|(name, field)| check_field(name, field)),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) => Ok(()),
    }
}

impl UserRouterSource {
    pub(super) async fn build_for_call(
        &self,
        document: Json,
    ) -> Result<UserRouter, UserConfigRefusal> {
        if let Json::Object(fields) = &document {
            ["model_list", "search_tools", "default_litellm_params"]
                .into_iter()
                .chain(FALLBACK_FIELDS)
                .filter_map(|name| fields.get_key_value(name))
                .try_for_each(|(name, value)| check_field(name, value))?;
        }
        self.build(document).await
    }

    // _route_user_config_request's litellm.Router(**filtered_config)
    pub async fn build(&self, user_config: Json) -> Result<UserRouter, UserConfigRefusal> {
        let environment = self.state.shared.environment.clone();
        let construction = RouterConstruction::read(&self.state.shared.secrets, &environment);
        let model_cost = Arc::clone(&self.state.shared.model_cost);
        let mut blocking = JoinSet::new();
        // ConfigLoader joins its own load thread and chat_executor_over reads certificate files
        blocking
            .spawn_blocking(move || prepare(&environment, user_config, construction, model_cost));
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
    let declared = loaded.router_config.as_ref().unwrap_or(&loaded.config);
    let mut parts = router_parts(declared, cache_enabled, loaded.construction);
    parts.search_tools = loaded.search_tools;
    let built =
        ProxyRouter::build(parts).map_err(|source| UserRouterError::Router(Box::new(source)))?;
    let router = Arc::new(RouterHandle::new(Some(built)));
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

fn prepare(
    environment: &BTreeMap<String, String>,
    mut user_config: Json,
    construction: RouterConstruction,
    model_cost: Arc<CatalogStore>,
) -> Result<LoadedConfig, UserConfigRefusal> {
    let search_tools = take_search_tools(&mut user_config)?;
    let (config, router_config, cache_responses, carried_construction) =
        load_config(environment, user_config, construction, &model_cost)?;
    let random = StdRng::try_from_rng(&mut SysRng).map_err(UserRouterError::Random)?;
    let executor = chat_executor_over(&config, environment, random, model_cost)
        .map_err(|source| UserRouterError::Executor(Box::new(source)))?;
    let memory = LocalMemoryOps::new(CACHE_MAX_SIZE_PER_ITEM_KIB, wall_clock())
        .map_err(|source| UserRouterError::Cache(Box::new(source)))?;
    // Router.__init__'s own DualCache over a fresh InMemoryCache, with no Redis since load refused every Redis argument
    let settings = DualCacheSettings::from_environment(environment);
    Ok(LoadedConfig {
        config,
        router_config,
        cache_responses,
        search_tools,
        executor,
        cache: Arc::new(DualCache::new(Arc::new(memory), None, settings)),
        construction: carried_construction,
    })
}

// This argument bypasses the YAML loader, so it must pass the same environment scan as the remaining arguments.
fn take_search_tools(config: &mut Json) -> Result<Vec<SearchToolEntry>, UserConfigRefusal> {
    let Json::Object(fields) = config else {
        return Err(UserConfigRefusal::from(UserRouterError::NotObject));
    };
    let mut argument = JsonObject::new();
    argument.extend(fields.shift_remove_entry("search_tools"));
    reject_os_environ_references(&argument).map_err(UserRouterError::Environment)?;
    search_tools_from_value(argument.shift_remove("search_tools").unwrap_or(Json::Null))
}
