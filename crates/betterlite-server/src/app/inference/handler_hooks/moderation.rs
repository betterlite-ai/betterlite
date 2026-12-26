use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::operation::moderation::ModerationFailure;
use betterlite_core::routes::CallType;
use betterlite_openai::openai_base_config::Object as JsonMap;

use super::HandlerHooks;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::routes::chat::call_hooks::CallFailure;

#[async_trait]
pub(crate) trait ModerationHooks: Send + Sync {
    async fn pre_call(
        &self,
        key: &UserAPIKeyAuth,
        data: &mut JsonMap,
    ) -> Result<(), ProxyHookError>;

    fn succeeded(&self, call_id: &str);

    async fn failed(
        &self,
        key: &UserAPIKeyAuth,
        data: &JsonMap,
        failure: &CallFailure<ModerationFailure>,
    );
}

#[async_trait]
impl ModerationHooks for HandlerHooks {
    async fn pre_call(
        &self,
        key: &UserAPIKeyAuth,
        data: &mut JsonMap,
    ) -> Result<(), ProxyHookError> {
        self.pre_call(key, data, CallType::Moderation).await
    }

    fn succeeded(&self, call_id: &str) {
        self.succeeded(call_id);
    }

    async fn failed(
        &self,
        key: &UserAPIKeyAuth,
        data: &JsonMap,
        failure: &CallFailure<ModerationFailure>,
    ) {
        match failure {
            CallFailure::Hook(original) => self.failed(key, data, original).await,
            CallFailure::Call(problem) => {
                let error = ProxyHookError::Provider {
                    status: problem.status,
                    message: problem.message.clone(),
                };
                self.failed(key, data, &error).await;
            }
        }
    }
}
