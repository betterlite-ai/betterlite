pub mod containers;
pub mod error;
mod keys;
pub mod passthrough;
mod tests;
pub mod video;

use std::collections::BTreeMap;
use std::sync::Arc;

use betterlite_config::loader::ConfigLoader;
use betterlite_config::sections::deployment_construction::RouterConstruction;
use betterlite_config::types::Config;
use betterlite_core::api::user_router_ports::UserConfigRefusal;
use betterlite_models::decisions::Json;
use indexmap::IndexMap;
use serde::Serialize;
use tokio::task::JoinSet;

use self::error::UserRouterError;
use self::keys::{REDIS_ARGUMENTS, ROUTER_ARGUMENTS};
use crate::health_access_and_connections::credential_scope::reject_os_environ_references;
use crate::proxy_router::handle::RouterHandle;
use crate::state::ServerState;

// the proxy whose process-wide parts a user router shares; nothing a build makes is stored back into it
pub struct UserRouterSource {
    pub state: Arc<ServerState>,
}

// the per-request Router, which drops with the caller's last handle as user_router.discard() ends it
pub struct UserRouter {
    pub router: Arc<RouterHandle>,
}

// the kept arguments as one config document: model_list where config.yaml has it, the rest as its router_settings
#[derive(Serialize)]
struct UserDocument {
    #[serde(skip_serializing_if = "Option::is_none")]
    model_list: Option<Json>,
    router_settings: IndexMap<String, Json>,
}

struct LoadedConfig {
    config: Config,
    cache_responses: bool,
}

impl UserRouterSource {
    // _route_user_config_request's litellm.Router(**filtered_config)
    pub async fn build(&self, user_config: Json) -> Result<UserRouter, UserConfigRefusal> {
        let environment = self.state.shared.environment.clone();
        let mut blocking = JoinSet::new();
        // ConfigLoader joins its own load thread
        blocking.spawn_blocking(move || load(environment, user_config));
        let answer = blocking
            .join_next()
            .await
            .ok_or(UserRouterError::Unanswered)?;
        let loaded = answer.map_err(|source| UserRouterError::Join(Box::new(source)))??;
        let shared = &self.state.shared;
        // cache_responses only switches on a response cache the proxy already holds, never installs one
        let cache_enabled = loaded.cache_responses && shared.response_cache.get().is_some();
        let construction = RouterConstruction::read(&shared.secrets, &shared.environment);
        let router = Arc::new(RouterHandle::default());
        router
            .install_from_config(&loaded.config, cache_enabled, construction)
            .map_err(|source| UserRouterError::Router(Box::new(source)))?;
        Ok(UserRouter { router })
    }
}

// get_valid_args' filter, then the refusals a request-supplied Router argument earns before anything reads it
fn load(
    environment: BTreeMap<String, String>,
    user_config: Json,
) -> Result<LoadedConfig, UserRouterError> {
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
        lookup: environment,
    };
    Ok(LoadedConfig {
        config: loader
            .load(&source)
            .map_err(|error| UserRouterError::Load(Box::new(error)))?,
        cache_responses,
    })
}

// absent or null is Router.__init__'s False; any other type names the field, as docs/compatibility.md says
fn cache_flag(value: Option<&Json>) -> Result<bool, UserRouterError> {
    match value {
        None | Some(Json::Null) => Ok(false),
        Some(Json::Bool(flag)) => Ok(*flag),
        Some(Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => {
            Err(UserRouterError::CacheResponses)
        }
    }
}
