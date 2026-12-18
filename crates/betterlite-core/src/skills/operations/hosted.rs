mod files;
mod principal;
use crate::api::skills::create::hosted::{HostedCreateSkillRequest, HostedSkillsCreator};
use crate::api::skills::get_delete::handler::SkillsHandlerError;
use crate::api::skills::get_delete::hosted::{HostedSkillRequest, HostedSkillsHandler};
use crate::api::skills::list::hosted::{HostedListSkillsRequest, HostedSkillsLister};
use crate::skills::operations::{
    HostedSkillCreation, HostedSkillOps, HostedSkillOpsError, SkillTarget,
};
use crate::skills::store::SkillPage;
use crate::skills::store::repository::SkillRepository;
use betterlite_anthropic::skills::wire::{DeleteSkillResponse, ListSkillsResponse, Skill};
use betterlite_logging::logging_state::correlation::{
    CorrelationContext, CorrelationSettings, CorrelationSetup,
};
use betterlite_logging::logging_state::types::{
    CallbackPolicy, DynamicCallbacks, RequestLoggingFlags,
};
use betterlite_logging::logging_state::{LoggingInit, LoggingState};
use betterlite_redact::secret::{MINIMUM_CUSTOM_KEY_LENGTH, Redactor};
use chrono::Utc;
use files::{decode_uploads, upload_views};
use indexmap::IndexMap;
use principal::caller_principal;
use std::future::Future;
use std::time::Duration;
use uuid::Uuid;
macro_rules! skill_action {
    ($name:ident, $operation:ident, $call_type:literal, $output:ty) => {
        fn $name(
            &self,
            request: HostedSkillRequest<'_>,
        ) -> impl Future<Output = Result<$output, SkillsHandlerError>> + Send {
            async move {
                let principal = caller_principal(request.user_api_key_auth)?;
                let mut logging = call_logging($call_type, request.litellm_call_id)?;
                let target = SkillTarget {
                    logging: &mut logging,
                    id: request.skill_id,
                    principal: principal.as_ref(),
                    call_id: request.litellm_call_id,
                };
                HostedSkillOps::$operation(self, target)
                    .await
                    .map_err(|error| internal_error(error.to_string()))
            }
        }
    };
}
impl<R: SkillRepository> HostedSkillsHandler for HostedSkillOps<R> {
    skill_action!(get_skill, get_skill, "get_skill", Skill);
    skill_action!(
        delete_skill,
        delete_skill,
        "delete_skill",
        DeleteSkillResponse
    );
}
impl<R: SkillRepository> HostedSkillsCreator for HostedSkillOps<R> {
    fn create_skill(
        &self,
        request: HostedCreateSkillRequest<'_>,
    ) -> impl Future<Output = Result<Skill, SkillsHandlerError>> + Send {
        async move {
            let principal = caller_principal(request.user_api_key_auth)?;
            let decoded = request.files.map(decode_uploads).transpose()?;
            let files = decoded.as_deref().map(upload_views);
            let mut logging = call_logging("create_skill", request.litellm_call_id)?;
            let creation = HostedSkillCreation {
                display_title: request.display_title,
                description: request.description,
                instructions: request.instructions,
                files: files.as_deref(),
                file_content: None,
                file_name: None,
                file_type: None,
                metadata: request.metadata,
                user_id: request.user_id,
                principal: principal.as_ref(),
                litellm_call_id: request.litellm_call_id,
            };
            HostedSkillOps::create_skill(self, &mut logging, creation)
                .await
                .map_err(|error| internal_error(error.to_string()))
        }
    }
}
impl<R: SkillRepository> HostedSkillsLister for HostedSkillOps<R> {
    fn list_skills(
        &self,
        request: HostedListSkillsRequest<'_>,
    ) -> impl Future<Output = Result<ListSkillsResponse, SkillsHandlerError>> + Send {
        list_hosted(self, request)
    }
}

async fn list_hosted<R: SkillRepository>(
    operations: &HostedSkillOps<R>,
    request: HostedListSkillsRequest<'_>,
) -> Result<ListSkillsResponse, SkillsHandlerError> {
    let principal = caller_principal(request.user_api_key_auth)?;
    let mut logging = call_logging("list_skills", request.litellm_call_id)?;
    let page = SkillPage {
        limit: request.limit,
        offset: request.offset,
    };
    HostedSkillOps::list_skills(
        operations,
        &mut logging,
        page,
        principal.as_ref(),
        request.litellm_call_id,
    )
    .await
    .map_err(|error| internal_error(error.to_string()))
}
fn call_logging(
    call_type: &str,
    call_id: Option<&str>,
) -> Result<LoggingState, SkillsHandlerError> {
    let redactor = Redactor::new(MINIMUM_CUSTOM_KEY_LENGTH)
        .map_err(|error| internal_error(error.to_string()))?;
    let init = LoggingInit {
        model: String::new(),
        call_type: call_type.to_owned(),
        start_time: Utc::now().fixed_offset(),
        litellm_call_id: call_id.map_or_else(|| Uuid::new_v4().to_string(), str::to_owned),
        function_id: String::new(),
        messages: None,
        stream: None,
        litellm_trace_id: None,
        kwargs: IndexMap::new(),
        litellm_params: IndexMap::new(),
        callback_dynamic_params: IndexMap::new(),
        trusted_callback_vars: Vec::new(),
        standard_built_in_tools_params: IndexMap::new(),
        dynamic_callbacks: DynamicCallbacks::default(),
        applied_guardrails: None,
        request_logging: RequestLoggingFlags::default(),
        callback_policy: CallbackPolicy::default(),
    };
    let mut context = CorrelationContext::default();
    LoggingState::new(
        init,
        CorrelationSetup {
            context: &mut context,
            settings: CorrelationSettings::default(),
        },
        &redactor,
        || Uuid::new_v4().to_string(),
        Duration::default,
    )
    .map_err(|error| internal_error(HostedSkillOpsError::Context(error).to_string()))
}
// LiteLLM's hosted handler raises ValueError, which exception_type answers as a server-side connection error
const fn internal_error(message: String) -> SkillsHandlerError {
    SkillsHandlerError::Provider {
        status_code: 500,
        message,
        status_code_is_synthesized: true,
        body_code: None,
        body_message: None,
    }
}
fn field_error(field: &str) -> SkillsHandlerError {
    SkillsHandlerError::Provider {
        status_code: 400,
        message: format!("the {field} field does not have the declared type"),
        status_code_is_synthesized: false,
        body_code: None,
        body_message: None,
    }
}
