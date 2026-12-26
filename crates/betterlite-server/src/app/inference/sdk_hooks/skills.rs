use std::sync::Arc;

use async_trait::async_trait;
use betterlite_core::api::skills::hook::response::HookResponse;
use betterlite_core::routes::CallType;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_logging::callback_logger::CallbackLogger;
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_setup::hooks::{DeploymentHook, HookError};

use crate::app::inference::google_sdk_call::converted;
use crate::proxy_logging::adapters::skills::SkillsHook;

const CALLBACK_NAME: &str = "litellm_skills";

// SkillsInjectionHook as litellm.callbacks holds it: of the deployment hooks it only overrides the success one
pub struct SkillsDeployment {
    pub hook: Arc<SkillsHook>,
}

impl CallbackLogger for SkillsDeployment {
    fn callback_name(&self) -> &str {
        CALLBACK_NAME
    }
}

#[async_trait]
impl DeploymentHook for SkillsDeployment {
    async fn success_deployment_hook(
        &self,
        request_data: &RequestMap,
        response: &Json,
        _call_type: Option<CallType>,
    ) -> Result<Option<Json>, HookError> {
        let refused = |class: ErrorClass| HookError::Failed {
            hook: CALLBACK_NAME.to_owned(),
            message: class_message(&class),
        };
        let request: JsonMap = converted(request_data).map_err(refused)?;
        let fields: JsonMap = converted(response).map_err(refused)?;
        let answered = self
            .hook
            .post_call_success_deployment(&request, HookResponse::Dict(fields))
            .await
            .map_err(|error| HookError::Failed {
                hook: CALLBACK_NAME.to_owned(),
                message: error.to_string(),
            })?;
        match answered {
            None => Ok(None),
            Some(HookResponse::Dict(looped)) => converted(looped).map(Some).map_err(refused),
            // the loop keeps the shape it was given, so a JSON answer never comes back as a typed object
            Some(HookResponse::Object(_)) => Err(HookError::Failed {
                hook: CALLBACK_NAME.to_owned(),
                message: "the skills loop answered a typed object for a JSON answer".to_owned(),
            }),
        }
    }
}
