use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::hops::request_integer;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use serde_json::Number;

use super::super::access::{FALLBACK_DEPTH, current_tool};
use super::super::pipeline::SearchSteps;
use super::super::refusal;
use super::{ToolProvider, grant_failure};
use crate::guardrails::callback_caps::errors::ProxyHookError;

impl SearchSteps {
    pub(super) async fn user_search(
        &self,
        config: Json,
        mut args: RequestMap,
        key: &UserAPIKeyAuth,
    ) -> Result<Json, ProxyHookError> {
        let user = self.users.build(config).await.map_err(refusal)?;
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
        let executor = SearchHops::new(provider, &mut args)?;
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
            .map_err(|error| self.failure(&error.class()))?;
        let GenericOutcome::Json(Json::Object(mut fields)) = outcome else {
            return Err(ProxyHookError::Other("expected a search object".to_owned()));
        };
        fields.shift_remove("_hidden_params");
        Ok(Json::Object(fields))
    }
}

// The search adapter consumes model before calling the executor. Keep the starting
// depth so only a new hop can replace the adapter's original tool stamp.
struct SearchHops {
    provider: ToolProvider,
    initial_depth: i64,
}

impl SearchHops {
    fn new(provider: ToolProvider, args: &mut RequestMap) -> Result<Self, ProxyHookError> {
        let initial_depth = request_integer(args, FALLBACK_DEPTH)
            .map_err(|error| ProxyHookError::Other(error.to_string()))?
            .unwrap_or_default();
        // Bind the depth even when omitted so a tool default cannot supply it.
        args.insert(
            FALLBACK_DEPTH.to_owned(),
            Json::Number(Number::from(initial_depth)),
        );
        Ok(Self {
            provider,
            initial_depth,
        })
    }
}

#[async_trait]
impl GenericCallExecutor for SearchHops {
    async fn call(&self, mut request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        let name = current_tool(&request.args, self.initial_depth)?;
        self.provider
            .check_target(name)
            .await
            .map_err(|error| grant_failure(error).class)?;
        request.args.shift_remove(FALLBACK_DEPTH);
        let body = self
            .provider
            .client
            .selected(request.args)
            .await
            .map_err(|error| error.class)?;
        Ok(GenericOutcome::Json(body))
    }
}
