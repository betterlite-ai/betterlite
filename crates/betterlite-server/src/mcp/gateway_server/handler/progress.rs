use std::sync::Arc;

use async_trait::async_trait;
use rmcp::RoleServer;
use rmcp::model::{ProgressNotificationParam, ProgressToken};
use rmcp::service::{Peer, RequestContext};

use crate::mcp::ops_gateway::operation::ProgressSink;

// _capture_host_progress_callback: without a token, or without a session to send through, no callback
pub(super) fn host_progress(context: &RequestContext<RoleServer>) -> Option<Arc<dyn ProgressSink>> {
    let token = context.meta.get_progress_token()?;
    Some(Arc::new(HostProgress {
        peer: context.peer.clone(),
        token,
    }))
}

// forward_progress: the Host's own notification, sent through the peer of the request that carried the token
pub(super) struct HostProgress {
    pub(super) peer: Peer<RoleServer>,
    pub(super) token: ProgressToken,
}

#[async_trait]
impl ProgressSink for HostProgress {
    async fn report(&self, progress: f64, total: Option<f64>) {
        let mut notification = ProgressNotificationParam::new(self.token.clone(), progress);
        if let Some(limit) = total {
            notification = notification.with_total(limit);
        }
        if let Err(error) = self.peer.notify_progress(notification).await {
            tracing::error!("Failed to forward progress to Host: {error}");
        }
    }
}
