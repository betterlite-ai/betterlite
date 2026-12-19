use std::sync::{Arc, Mutex};

use async_trait::async_trait;

use super::world::{World, lock};
use crate::team_delete::cache::JwtCacheKeys;
use crate::team_delete::error::TeamDeleteError;

pub struct FakeJwt {
    pub state: Arc<Mutex<World>>,
}

#[async_trait]
impl JwtCacheKeys for FakeJwt {
    async fn cache_keys(&self, hashed_tokens: &[String]) -> Result<Vec<String>, TeamDeleteError> {
        let state = lock(&self.state);
        if hashed_tokens.is_empty() {
            return Ok(Vec::new());
        }
        Ok(state.jwt_cache_keys.clone())
    }
}
