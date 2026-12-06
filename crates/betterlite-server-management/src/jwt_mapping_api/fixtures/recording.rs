use std::sync::{Arc, Mutex};

use super::super::cache::JwtMappingCache;
use super::super::error::JwtMappingCacheError;
use super::scripted::lock;

struct CacheState {
    calls: Vec<Vec<String>>,
    failing: bool,
}

#[derive(Clone)]
pub struct RecordingCache {
    state: Arc<Mutex<CacheState>>,
}

impl RecordingCache {
    #[must_use]
    pub fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(CacheState {
                calls: Vec::new(),
                failing: false,
            })),
        }
    }

    #[must_use]
    pub fn failing() -> Self {
        let cache = Self::new();
        lock(&cache.state).failing = true;
        cache
    }

    #[must_use]
    pub fn calls(&self) -> Vec<Vec<String>> {
        lock(&self.state).calls.clone()
    }
}

impl Default for RecordingCache {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait::async_trait]
impl JwtMappingCache for RecordingCache {
    async fn evict(&self, cache_keys: &[String]) -> Result<(), JwtMappingCacheError> {
        let mut state = lock(&self.state);
        state.calls.push(cache_keys.to_vec());
        if state.failing {
            return Err(JwtMappingCacheError);
        }
        drop(state);
        Ok(())
    }
}
