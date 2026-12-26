use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_passthrough::passthrough_reply::hooks::{ReplyHooks, UpstreamView};

use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_logging::state::{ProxyLogging, route_hooks};

// The reply code's two ProxyLogging calls over the shared ProxyLogging
pub struct ReplyHooksAdapter {
    pub proxy_logging: Arc<ProxyLogging>,
}

#[async_trait]
impl ReplyHooks for ReplyHooksAdapter {
    // an httpx response has no JSON form a callback could read, so the hook sees None as for a reply without a body
    async fn response_headers(
        &self,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        _upstream: UpstreamView<'_>,
        request_headers: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        // ast-grep-ignore: no-long-names - ProxyLogging owns this hook name
        route_hooks::post_call_response_headers_hook(
            &self.proxy_logging,
            data,
            key,
            &JsonValue::Null,
            Some(request_headers),
        )
        .await
    }

    // the hook may write into its data, but the reply code holds self.data read-only, so a copy takes the writes
    async fn success_json(
        &self,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        body: JsonValue,
    ) -> Result<JsonValue, ProxyHookError> {
        let mut request_data = data.clone();
        route_hooks::post_call_success_hook(&self.proxy_logging, &mut request_data, key, body).await
    }
}
