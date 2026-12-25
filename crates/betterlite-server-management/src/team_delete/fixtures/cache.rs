use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::auth_invalidation::error::InvalidationError;
use betterlite_cache::backend::BackendError;

use super::world::{Stage, World, lock};
use crate::team_delete::cache::TeamDeleteCache;

pub struct FakeCache {
    pub state: Arc<Mutex<World>>,
}

#[async_trait]
impl TeamDeleteCache for FakeCache {
    async fn delete_key_objects(&self, hashed_tokens: &[String]) {
        let Some(event) = joined("key_cache", hashed_tokens) else {
            return;
        };
        lock(&self.state).events.push(event);
    }

    async fn evict_jwt_keys(&self, cache_keys: &[String]) {
        if let Some(event) = joined("jwt_evict", cache_keys) {
            lock(&self.state).events.push(event);
        }
    }

    async fn delete_team_object(&self, team_id: &str, team_alias: Option<&str>) {
        let alias = team_alias.unwrap_or_default();
        lock(&self.state)
            .events
            .push(format!("team_cache:{team_id}:{alias}"));
    }

    async fn evict_member_objects(&self, user_ids: &[String]) {
        if user_ids.is_empty() {
            return;
        }
        lock(&self.state)
            .events
            .push(format!("member_evict:{}", user_ids.join(",")));
    }

    async fn invalidate_member_spend(
        &self,
        user_id: &str,
        team_id: &str,
    ) -> Result<(), InvalidationError> {
        let mut state = lock(&self.state);
        state
            .events
            .push(format!("member_spend:{team_id}:{user_id}"));
        if state.fail_at == Some(Stage::MemberSpend) {
            return Err(InvalidationError::Memory(Box::new(
                BackendError::Unsupported("test"),
            )));
        }
        drop(state);
        Ok(())
    }
}

fn joined(name: &str, values: &[String]) -> Option<String> {
    if values.is_empty() {
        return None;
    }
    Some(format!("{name}:{}", values.join(",")))
}
