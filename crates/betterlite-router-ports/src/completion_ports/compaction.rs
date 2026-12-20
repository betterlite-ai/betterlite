use std::sync::Arc;

use async_trait::async_trait;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::ports::Compaction;
use betterlite_sdk::router_completion::types::{Deployment, RouterError};

use crate::router_source::RouterSource;

// B336's compact_to_fit: the chat-surface compaction has not been built, so the request passes through unchanged.
pub struct CompactionAdapter {
    pub source: Arc<dyn RouterSource>,
}

#[async_trait]
impl Compaction for CompactionAdapter {
    async fn compact(
        &self,
        _deployment: &Deployment,
        request: RequestMap,
        _surface: &str,
    ) -> Result<RequestMap, RouterError> {
        let _router = self.source.current()?;
        Ok(request)
    }
}
