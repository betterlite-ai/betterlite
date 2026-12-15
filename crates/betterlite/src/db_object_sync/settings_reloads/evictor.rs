use std::io;

use betterlite_cache::backend::memory::MemoryCacheOps;
use betterlite_db::reload_schedule::evictor::{ConfigParamEvictor, EvictError, EvictFuture};
use betterlite_server_ops::config_param_cache::ConfigParamCache;

pub(super) struct CacheEvictor<'view, 'cache, Memory: MemoryCacheOps> {
    pub(super) cache: &'view ConfigParamCache<'cache, Memory>,
}

impl<Memory: MemoryCacheOps> ConfigParamEvictor for CacheEvictor<'_, '_, Memory> {
    fn evict_param<'call>(&'call self, param_name: &'call str) -> EvictFuture<'call> {
        let cache = self.cache;
        Box::pin(async move {
            cache
                .evict(param_name)
                .await
                .map_err(|source| EvictError::Io {
                    param_name: param_name.to_owned(),
                    source: io::Error::other(source.to_string()),
                })
        })
    }
}
