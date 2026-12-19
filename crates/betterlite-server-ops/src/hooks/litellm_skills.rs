use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::skills::continuation::ContinuationLoop as _;
use betterlite_core::api::skills::continuation::error::SkillsLoopError;
use betterlite_core::api::skills::hook::SkillsInjectionHook;
use betterlite_core::api::skills::hook::execution::SkillsSandbox;
use betterlite_core::api::skills::hook::response::HookResponse;
use betterlite_core::api::skills::hook::settings::HookSettings;
use betterlite_core::api::skills::wiring::lookup::SkillLookup;
use betterlite_core::api::skills::wiring::messages::{
    MessagesDispatchContinuation, MessagesDispatchService,
};
use betterlite_core::api::skills::wiring::pre_call::PreCallHook as _;
use betterlite_core::api::skills::wiring::request::{skills_request_data, stored_skills_state};
use betterlite_core::routes::hook_call_type::HookCallType;
use betterlite_openai::openai_base_config::Object as JsonMap;

use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_guardrails::guardrails::callback_caps::traits::{
    GuardrailCallback, HeaderHooks, HookOverrides, PostCallHooks, PreCallReturn, ProxyCallback,
    RequestHooks, StreamingHooks,
};

mod tests;

pub struct SkillsProxyHook<Lookup, PromptHandler, Sandbox, Messages> {
    hook: SkillsInjectionHook<PromptHandler, Sandbox>,
    lookup: Lookup,
    continuation: MessagesDispatchContinuation<Messages>,
}

impl<Lookup, PromptHandler, Sandbox, Messages>
    SkillsProxyHook<Lookup, PromptHandler, Sandbox, Messages>
where
    Lookup: Sync,
    PromptHandler: Sync,
    Sandbox: SkillsSandbox + Sync,
    Messages: MessagesDispatchService + Sync,
{
    // PROXY_HOOKS builds the hook with no kwargs, so HookSettings is the default HookKwargs conversion
    #[must_use]
    pub const fn new(
        lookup: Lookup,
        prompt_handler: PromptHandler,
        executor: Sandbox,
        messages: Messages,
        settings: HookSettings,
    ) -> Self {
        Self {
            hook: SkillsInjectionHook {
                prompt_handler,
                executor,
                settings,
            },
            lookup,
            continuation: MessagesDispatchContinuation { dispatch: messages },
        }
    }

    // The post-call half the deployment loop will call once B5367 and B5368 add one
    pub async fn post_call_success_deployment(
        &self,
        request_data: &JsonMap,
        response: HookResponse,
    ) -> Result<Option<HookResponse>, SkillsLoopError> {
        let skills = stored_skills_state(request_data);
        let data = skills_request_data(request_data, skills);
        self.hook
            .post_call_success(&data, response, &self.continuation)
            .await
    }
}

#[async_trait]
impl<Lookup, PromptHandler, Sandbox, Messages> ProxyCallback
    for SkillsProxyHook<Lookup, PromptHandler, Sandbox, Messages>
where
    Lookup: SkillLookup + Send + Sync,
    PromptHandler: Send + Sync,
    Sandbox: SkillsSandbox + Send + Sync,
    Messages: MessagesDispatchService + Send + Sync,
{
    fn overrides(&self) -> HookOverrides {
        HookOverrides {
            apply_guardrail: false,
            filter_listed_models: false,
            request: RequestHooks {
                pre_call: true,
                moderation: false,
            },
            post_call: PostCallHooks::default(),
            headers: HeaderHooks::default(),
            streaming: StreamingHooks::default(),
        }
    }

    fn class_name(&self) -> &'static str {
        "SkillsInjectionHook"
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

    async fn pre_call(
        &self,
        user_api_key_dict: &UserAPIKeyAuth,
        data: &mut JsonMap,
        call_type: HookCallType,
    ) -> Result<PreCallReturn, ProxyHookError> {
        let HookCallType::Known(known) = call_type else {
            return Ok(PreCallReturn::Unchanged);
        };
        self.hook
            .pre_call(user_api_key_dict, data, known, &self.lookup)
            .await
            .map_err(|error| ProxyHookError::Http {
                status: 400,
                detail: error.to_string(),
            })?;
        Ok(PreCallReturn::Unchanged)
    }
}
