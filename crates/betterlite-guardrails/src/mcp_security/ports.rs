use std::collections::BTreeSet;

use async_trait::async_trait;

// The registry sits behind the async lock a reload holds, so the read waits for it instead of guessing.
#[async_trait]
pub trait RegisteredServers: Send + Sync {
    async fn server_ids(&self) -> BTreeSet<String>;
}
