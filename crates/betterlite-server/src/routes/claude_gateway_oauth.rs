use std::sync::Arc;

use axum::Router;
use betterlite_redis::redis_cache::RedisCache;
use betterlite_server_management::cli_login_flow::cache::{Local, Shared, Store, Stores};
use chrono::Utc;

use crate::api::claude_gateway_oauth::{Gateway, mount};
use crate::routes::with_request_timeout;
use crate::state::ServerState;

pub(crate) fn routes(state: &Arc<ServerState>) -> Router {
    let public = state.shared.sso.get().map(|loaded| loaded.public.clone());
    let stores = match &state.shared.redis.usage {
        Some(redis) => Stores {
            redis: Some(Arc::new(Shared(Arc::<RedisCache>::clone(redis)))),
            local: None,
        },
        None => Stores {
            redis: None,
            local: Local::from_clock(Arc::new(Utc::now)).map(|store| -> Arc<dyn Store> { store }),
        },
    };
    with_request_timeout(mount(Arc::new(Gateway::new(
        &state.config,
        public,
        stores,
        Arc::new(Utc::now),
    ))))
}
