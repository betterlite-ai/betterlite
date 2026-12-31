pub(super) mod tests;

use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::user_router_ports::{UserConfigRefusal, UserRouterPorts};
use betterlite_core::api::video_router_calls::calls::VideoRouterCalls;
use betterlite_models::decisions::Json;
use betterlite_sdk::router_video::RouterVideo;

use super::UserRouterSource;

// the user Router's own avideo_* methods: factory_function over its generic call, with no proxy admission
#[async_trait]
impl UserRouterPorts<dyn VideoRouterCalls> for UserRouterSource {
    async fn for_config(
        &self,
        user_config: Json,
    ) -> Result<Arc<dyn VideoRouterCalls>, UserConfigRefusal> {
        let user = self.build(user_config).await?;
        Ok(Arc::new(RouterVideo::new(Arc::clone(&user.calls.generic))))
    }
}
