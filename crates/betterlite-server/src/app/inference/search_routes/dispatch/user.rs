use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_error::error::ErrorClass;
use betterlite_error::error::details::ResponseDetails;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};

use super::super::access::SearchTargets;
use super::super::pipeline::SearchSteps;
use super::super::refusal;
use super::{ToolProvider, grant_failure};
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::proxy_router::handle::RouterHandle;

impl SearchSteps {
    pub(super) async fn user_search(
        &self,
        config: Json,
        mut args: RequestMap,
        key: &UserAPIKeyAuth,
    ) -> Result<Json, ProxyHookError> {
        let user = self.users.build_for_call(config).await.map_err(refusal)?;
        let caller = Arc::new(key.clone());
        let provider = ToolProvider {
            authorized: match args.get("search_tool_name") {
                Some(Json::Text(name)) => Some(name.clone()),
                None | Some(_) => None,
            },
            teams: Arc::clone(&self.teams),
            caller: Arc::clone(&caller),
            client: Arc::clone(&self.client),
        };
        // factory_function binds these separately and the search adapter receives only kwargs.
        args.shift_remove("custom_llm_provider");
        args.shift_remove("client");
        let executor = SearchHops::new(provider, &user.router)?;
        let request = GenericRequest {
            call_type: "asearch".to_owned(),
            args,
            caller: Some(caller),
            logging: None,
        };
        let outcome = user
            .calls
            .call_types
            .search
            .search(request, Arc::new(executor))
            .await
            .map_err(|error| self.failure(&user_error(error.class())))?;
        let GenericOutcome::Json(Json::Object(mut fields)) = outcome else {
            return Err(ProxyHookError::Other("expected a search object".to_owned()));
        };
        fields.shift_remove("_hidden_params");
        Ok(Json::Object(fields))
    }
}

// The adapter keeps selection failures unclassified for retries and passes only their text to the route.
fn user_error(class: ErrorClass) -> ErrorClass {
    let ErrorClass::Unclassified(context) = class else {
        return class;
    };
    let message = &context.message;
    let missing = message.starts_with("Search tool '")
        && message.ends_with("' not found in router.search_tools");
    let provider = message
        .starts_with("search_provider not found in litellm_params for search tool '")
        && message.ends_with('\'');
    if missing || provider {
        return ErrorClass::BadRequest(Box::new(ResponseDetails::from(*context)));
    }
    ErrorClass::Unclassified(context)
}

struct SearchHops {
    provider: ToolProvider,
    targets: SearchTargets,
}

impl SearchHops {
    fn new(provider: ToolProvider, user: &RouterHandle) -> Result<Self, ProxyHookError> {
        let router = user
            .get()
            .ok_or_else(|| ProxyHookError::Other("missing user router".to_owned()))?;
        Ok(Self {
            provider,
            targets: SearchTargets::bind(&router.search_tools),
        })
    }
}

#[async_trait]
impl GenericCallExecutor for SearchHops {
    async fn call(&self, mut request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let name = self.targets.current_tool(&mut request.args)?;
        self.provider
            .check_target(name)
            .await
            .map_err(|error| grant_failure(error).class)?;
        request.args.shift_remove("fallback_depth");
        let body = self
            .provider
            .client
            .selected(request.args)
            .await
            .map_err(|error| error.class)?;
        Ok(GenericOutcome::Json(body))
    }
}
