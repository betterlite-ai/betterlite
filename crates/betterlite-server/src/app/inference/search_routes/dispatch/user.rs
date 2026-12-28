mod tests;

use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_call_types::ports::{Executor, Search};
use betterlite_sdk::router_completion::types::{AsyncAnswer, RouterError};

use super::super::pipeline::SearchSteps;
use super::super::provider::SearchClient;
use super::super::refusal;
use crate::guardrails::callback_caps::errors::ProxyHookError;

pub(super) async fn search(
    steps: &SearchSteps,
    config: Json,
    mut args: RequestMap,
    key: &UserAPIKeyAuth,
) -> Result<Json, ProxyHookError> {
    let user = steps.users.build_for_call(config).await.map_err(refusal)?;
    let router = user
        .router
        .get()
        .ok_or_else(|| ProxyHookError::Other("missing user router".to_owned()))?;
    // factory_function binds these separately and the search adapter receives only kwargs.
    args.shift_remove("custom_llm_provider");
    args.shift_remove("client");
    steps
        .routed(&router, args, key, Some(&user))
        .await
        .map_err(|error| steps.failure(&error.class))
}

// The adapter keeps selection failures unclassified for retries and passes only their text to the route.
fn selection_failure(message: &str) -> bool {
    let missing = message.starts_with("Search tool '")
        && message.ends_with("' not found in router.search_tools");
    let provider = message
        .starts_with("search_provider not found in litellm_params for search tool '")
        && message.ends_with('\'');
    missing || provider
}

pub(super) struct SearchHop {
    pub(super) search: Arc<dyn Search>,
    pub(super) denial: Mutex<Option<ErrorClass>>,
}

impl SearchHop {
    pub(super) async fn run(
        &self,
        mut args: RequestMap,
        caller: Option<Arc<UserAPIKeyAuth>>,
        executor: Executor,
    ) -> Result<AsyncAnswer, RouterError> {
        // model is the walk's current group, while search_tool_name still names the initial tool.
        args.shift_remove("search_tool_name");
        args.insert("disable_fallbacks".to_owned(), Json::Bool(true));
        let request = GenericRequest {
            call_type: "asearch".to_owned(),
            args,
            caller,
            logging: None,
        };
        let outcome = self
            .search
            .search(request, executor)
            .await
            .map_err(|error| RouterError::from(error.class()))?;
        let GenericOutcome::Json(body) = outcome else {
            return Err(RouterError::from("expected a search object"));
        };
        Ok(AsyncAnswer::Response(Box::new(body)))
    }

    pub(super) fn exhausted(&self, class: ErrorClass) -> ErrorClass {
        let ErrorClass::Unclassified(context) = class else {
            return class;
        };
        if !selection_failure(&context.message) {
            return ErrorClass::Unclassified(context);
        }
        let denied = self
            .denial
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        denied.unwrap_or_else(|| ErrorClass::BadRequest(Box::new(ResponseDetails::from(*context))))
    }
}

#[async_trait]
impl GenericCallExecutor for SearchClient {
    async fn call(&self, mut request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        request.args.shift_remove("fallback_depth");
        let body = self
            .selected(request.args)
            .await
            .map_err(|error| error.class)?;
        Ok(GenericOutcome::Json(body))
    }
}
