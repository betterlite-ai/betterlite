use super::host::{Capacity, PredictionHost};
use betterlite_anthropic::{
    cache_aware_routing::AnthropicCacheRouting, cache_prediction_targets::counting::TokenCounter,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_models::decisions::Json;
use betterlite_rate_limit::pre_call_hook::PreCallHookError;
use secrecy::SecretString;
use tokio::sync::Mutex;

pub(super) struct CapacityCounter<'request, H> {
    pub host: &'request H,
    pub limiter: &'request dyn Capacity,
    pub caller: &'request UserAPIKeyAuth,
    pub model: &'request str,
    pub data: &'request RequestData,
    pub failure: Mutex<Option<PreCallHookError>>,
}

impl<H: PredictionHost> TokenCounter for CapacityCounter<'_, H> {
    async fn count(&self, model: &str, api_key: &SecretString, body: &Json) -> Option<i64> {
        let _guard = match self
            .limiter
            .acquire(self.caller, self.model, self.data)
            .await
        {
            Ok(guard) => guard,
            Err(error) => {
                *self.failure.lock().await = Some(error);
                return None;
            }
        };
        let resolution = self.host.resolution();
        let services = self.host.services(&resolution);
        AnthropicCacheRouting::count_tokens(
            self.host.counter(),
            services.settings,
            model,
            api_key,
            body,
        )
        .await
    }
}
