use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::api::request_destination::RequestData;
use betterlite_server_ops::decisions_routes::error::DecisionsRouteError;
use betterlite_server_ops::decisions_routes::state::{
    DecisionPreparation, DecisionRoute, PreCallInput as HookInput, PreparationInput,
    PreparedDecision,
};

use super::VERSION;
use crate::app::inference::google_sdk_call::converted;
use crate::custom_headers::input::KeyHeaderView;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::pre_call::route_type::RouteType;
use crate::pre_call::step_port::{PreCall, PreCallInput, PreCallOutput};

// common_processing_pre_call_logic, which stamps the call id and runs proxy_logging_obj.pre_call_hook in one step
pub(super) struct DecisionSetup {
    pub(super) step: Arc<dyn PreCall<UserAPIKeyAuth>>,
}

#[async_trait]
impl DecisionPreparation for DecisionSetup {
    async fn prepare(
        &self,
        input: PreparationInput<'_>,
    ) -> Result<PreparedDecision, DecisionsRouteError> {
        let route_type = match input.route {
            DecisionRoute::Decisions => RouteType::Decisions,
            DecisionRoute::SystemOne => RouteType::Systemone,
        };
        let step = PreCallInput {
            data: converted(input.data)?,
            request: input.request,
            key: input.key,
            route_type,
            version: Some(VERSION),
            // base_process_llm_request gets model=None from both decisions routes
            model: None,
            skip_guardrails: false,
        };
        let PreCallOutput { data, logging } =
            self.step
                .pre_call(step)
                .await
                .map_err(|error| DecisionsRouteError::PreCall {
                    failure: error.failure,
                    // common_processing_pre_call_logic stamps the call id into self.data before the hooks that can refuse
                    data: Box::new(error.data),
                })?;
        let key = KeyHeaderView::from_key(input.key).map_err(|error| {
            DecisionsRouteError::Pipeline(ProxyHookError::Other(error.to_string()))
        })?;
        Ok(PreparedDecision {
            data: converted(&data)?,
            call_id: logging.litellm_call_id.clone(),
            key,
            version: Some(VERSION.to_owned()),
            logging: Arc::new(Mutex::new(logging)),
        })
    }

    // the step above already ran the pre-call hook where common_processing_pre_call_logic runs it, so its data goes on as it is
    async fn pre_call_hook(
        &self,
        input: HookInput<'_>,
    ) -> Result<RequestData, DecisionsRouteError> {
        Ok(input.data.clone())
    }
}
