pub(super) mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use betterlite_core::api::video_router_calls::calls::VideoRouterCalls;
use betterlite_core::api::video_router_calls::user_config::VideoUserPorts;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_video::RouterVideo;

use super::UserRouterSource;
use crate::state::ServerState;

struct VideoSource {
    source: UserRouterSource,
    caller: Arc<UserAPIKeyAuth>,
}

pub(crate) fn video_ports(state: &Arc<ServerState>, key: &UserAPIKeyAuth) -> Arc<VideoUserPorts> {
    Arc::new(VideoSource {
        source: UserRouterSource {
            state: Arc::clone(state),
        },
        caller: Arc::new(key.clone()),
    })
}

#[async_trait]
impl UserRouterPorts<dyn VideoRouterCalls> for VideoSource {
    async fn for_config(
        &self,
        user_config: Json,
    ) -> Result<Arc<dyn VideoRouterCalls>, UserConfigRefusal> {
        let user = self.source.build_for_call(user_config).await?;
        let mut router = RouterVideo::new(Arc::clone(&user.calls.generic));
        router.scope.caller = Some(Arc::clone(&self.caller));
        Ok(Arc::new(router))
    }
}
