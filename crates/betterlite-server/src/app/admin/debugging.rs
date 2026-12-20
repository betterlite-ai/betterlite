use std::sync::Arc;

use axum::Router;
use axum::extract::{MatchedPath, Request};
use betterlite_cache::backend::memory::MemoryCacheOps as _;
use betterlite_cache::backend::memory::local::LocalMemoryOps;
use betterlite_core::caching::lookup::json::cache_value_json;

use crate::app::callbacks::catalog::prometheus::router::LiveRouterPorts;
use crate::debug_routes::cache_memory::{CacheSnapshot, CacheSource};
use crate::debug_routes::{self, DebugRoutesState};
use crate::state::ServerState;

mod tests;

// Only admit actual matches so the fallback stays a 404 when profiling is off.
pub(crate) fn is_mounted(request: &Request) -> bool {
    request
        .extensions()
        .get::<MatchedPath>()
        .is_some_and(|path| {
            matches!(
                path.as_str(),
                "/debug/asyncio-tasks"
                    | "/memory-usage"
                    | "/memory-usage-in-mem-cache"
                    | "/memory-usage-in-mem-cache-items"
                    | "/debug/memory/summary"
                    | "/debug/memory/details"
                    | "/debug/memory/gc/configure"
                    | "/otel-spans"
            )
        })
}

pub(crate) fn mount(router: Router, state: &Arc<ServerState>) -> Router {
    let shared = &state.shared;
    let auth = &shared.auth_cache;
    // AuthCache selects the key-object partition by the shape of a token digest.
    let digest = "0".repeat(64);
    let logging = shared.proxy_logging.internal_usage_cache();
    let sources = DebugRoutesState {
        user_api_key_cache: Arc::<LocalMemoryOps>::clone(auth.in_memory_cache_for("")),
        user_key_object_cache: Arc::<LocalMemoryOps>::clone(auth.in_memory_cache_for(&digest)),
        llm_router_cache: Some(Arc::new(LiveRouterPorts {
            views: Arc::clone(&shared.router_views),
            counters: Arc::clone(&shared.cache),
        })),
        proxy_logging_cache: Arc::<LocalMemoryOps>::clone(&logging.in_memory_cache),
        // The callback registry keeps its exporter private.
        spans: None,
    };
    router.merge(debug_routes::router(sources, &shared.environment))
}

impl CacheSource for LiveRouterPorts {
    fn snapshot(&self) -> CacheSnapshot {
        // Database sync can install the router after the HTTP routes are built.
        if self.views.current().is_none() {
            return CacheSnapshot::default();
        }
        self.counters.in_memory_cache.snapshot()
    }
}

impl CacheSource for LocalMemoryOps {
    fn snapshot(&self) -> CacheSnapshot {
        let mut snapshot = CacheSnapshot::default();
        let entries = self.ttl_entries().unwrap_or_else(|error| {
            tracing::warn!(%error, "could not enumerate the local cache");
            Vec::new()
        });
        for (key, expiry) in entries {
            match self.get_cache(&key) {
                Ok(Some(value)) => {
                    snapshot
                        .cache_dict
                        .insert(key.clone(), cache_value_json(&value));
                    snapshot.ttl_dict.insert(key, expiry);
                }
                // A read can expire a key that was present in the TTL list.
                Ok(None) => {}
                Err(error) => tracing::warn!(%error, "could not read a local cache entry"),
            }
        }
        snapshot
    }
}
