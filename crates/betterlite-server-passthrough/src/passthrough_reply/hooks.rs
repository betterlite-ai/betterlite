use std::collections::BTreeMap;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;

// The upstream reply as the response headers hook sees it
#[derive(Clone, Copy)]
pub struct UpstreamView<'view> {
    pub status: u16,
    pub headers: &'view [(String, String)],
}

// The two ProxyLogging calls reply shaping makes besides the de-anonymize hook; the failure hook runs in handle_llm_api_exception
#[async_trait]
pub trait ReplyHooks: Send + Sync {
    // post_call_response_headers_hook, with the upstream reply as the response
    async fn response_headers(
        &self,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        upstream: UpstreamView<'_>,
        request_headers: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String>;

    // post_call_success_hook on a parsed JSON body
    async fn success_json(
        &self,
        data: &JsonMap,
        key: &UserAPIKeyAuth,
        body: JsonValue,
    ) -> Result<JsonValue, ProxyHookError>;
}

// What every reply step reads from the processor: the request data, the caller, the gate's answer and the hooks
pub struct ReplyScope<'scope, Hooks, Hook> {
    pub data: &'scope JsonMap,
    pub key: &'scope UserAPIKeyAuth,
    pub request_headers: &'scope BTreeMap<String, String>,
    // _has_post_call_guardrails_for_passthrough, asked once per request
    pub guardrail_runs: bool,
    pub hooks: &'scope Hooks,
    // B3678's PostCallSuccessHook, B8656's ProxyPostCallHook in production
    pub de_anonymize: &'scope Hook,
}
