use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_config::sections::settings::JsonValue;
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    GuardrailCallback, HeaderHooks, HeadersContext, HookOverrides, PostCallHooks, PreCallReturn,
    ProxyCallback, RequestHooks, StreamingHooks,
};

use crate::hooks::mcp_semantic_filter::SemanticToolFilterHook;

// LiteLLM raises HTTPException(status_code=400, detail={"error": str(e)}) for a context window block
const CONTEXT_WINDOW_STATUS: u16 = 400;

pub struct SemanticFilterCallback {
    pub hook: Arc<SemanticToolFilterHook>,
}

#[async_trait]
impl ProxyCallback for SemanticFilterCallback {
    // the class defines async_pre_call_hook and async_post_call_response_headers_hook with litellm_call_info
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: false,
            },
            post_call: PostCallHooks {
                success: false,
                failure: false,
            },
            headers: HeaderHooks {
                response_headers: true,
                accepts_call_info: true,
            },
            streaming: StreamingHooks {
                chunk: false,
                iterator: false,
            },
        }
    }

    fn class_name(&self) -> &'static str {
        "SemanticToolFilterHook"
    }

    fn is_base_logger(&self) -> bool {
        false
    }

    fn enforces_request_content(&self) -> bool {
        false
    }

    fn use_native_lifecycle_hooks(&self) -> bool {
        false
    }

    fn guardrail(&self) -> Option<&dyn GuardrailCallback> {
        None
    }

    // the hook edits the request in place and hands no new map back
    async fn pre_call(
        &self,
        user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        self.hook
            .pre_call(user_api_key_dict, data, call_type)
            .await
            .map_err(|error| ProxyHookError::Http {
                status: CONTEXT_WINDOW_STATUS,
                detail: error.message,
            })?;
        Ok(PreCallReturn::Unchanged)
    }

    async fn response_headers(
        &self,
        data: &JsonMap,
        _user_api_key_dict: &UserAPIKeyAuth,
        _response: &JsonValue,
        _context: &HeadersContext<'_>,
    ) -> Result<BTreeMap<String, String>, ProxyHookError> {
        Ok(SemanticToolFilterHook::response_headers(data))
    }
}
