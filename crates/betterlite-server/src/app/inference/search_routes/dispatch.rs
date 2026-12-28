use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_resource_grants::search::{
    can_key_call_search_tool, can_team_call_search_tool,
};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_error::envelope::WireField;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
use betterlite_router::search_tool_routing::attempt::select_attempt;
use betterlite_router::search_tool_routing::entry::SearchToolList;
use betterlite_router::search_tool_routing::error::SearchToolRoutingError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_call_contract::error::GenericError;
use betterlite_sdk::router_call_contract::{GenericCallExecutor, GenericOutcome, GenericRequest};
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError,
};
use betterlite_server_ops::search_call_routes::ports::SearchTeamLookup;

use super::access::{SearchGrantError, grant_failure};
use super::pipeline::SearchSteps;
use super::provider::SearchClient;
use super::refusal;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::user_router::take_user_config;
use crate::guardrails::callback_caps::errors::ProxyHookError;
use crate::messages_call::plan::{MessagesRoute, plan_messages_route, route_input};
use crate::messages_call::{merge_overrides, team_model};
use crate::proxy_router::router::ProxyRouter;

const MODEL: &str = "model";

impl SearchSteps {
    pub(super) async fn route(
        &self,
        mut args: RequestMap,
        key: &UserAPIKeyAuth,
    ) -> Result<Json, ProxyHookError> {
        if let Some(config) = take_user_config(&mut args) {
            return self.user_search(config, args, key).await;
        }
        let mut data: JsonMap = converted(args).map_err(|class| self.failure(&class))?;
        let server = &self.client.server;
        let user_model = server.shared.cli.user_model.as_deref();
        let input = route_input("asearch", &data, auth_is_proxy_admin(key), user_model);
        if !input.has_api_key_or_base.0 {
            merge_overrides(&mut data);
        }
        let mut request: RequestMap = converted(data).map_err(|class| self.failure(&class))?;
        let Some(router) = server.shared.router.get() else {
            let direct = self.client.direct(request).await;
            return direct.map_err(|error| self.failure(&error.class));
        };
        let rejected = |status, detail: &str| ProxyHookError::Http {
            status,
            detail: detail.to_owned(),
        };
        match plan_messages_route(&input, Some(self.routing.as_ref())) {
            MessagesRoute::Router { .. } => {
                if let Some(mapped) = team_model(self.routing.as_ref(), &input) {
                    request.insert(MODEL.to_owned(), Json::Text(mapped));
                }
                self.routed(&router, request, key).await
            }
            MessagesRoute::Direct => self.client.direct(request).await,
            MessagesRoute::Blocked => return Err(rejected(403, "the search model is blocked")),
            MessagesRoute::MissingModel
            | MessagesRoute::NotFound
            | MessagesRoute::A2aAgent
            | MessagesRoute::UserConfig => {
                return Err(rejected(400, "invalid search destination"));
            }
        }
        .map_err(|error| self.failure(&error.class))
    }

    async fn user_search(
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
            .search(request, Arc::new(provider))
            .await
            .map_err(|error| self.failure(&error.class()))?;
        let GenericOutcome::Json(Json::Object(mut fields)) = outcome else {
            return Err(ProxyHookError::Other("expected a search object".to_owned()));
        };
        fields.shift_remove("_hidden_params");
        Ok(Json::Object(fields))
    }

    // Search uses the shared retry and fallback walk, with a tool pick in place of a model deployment pick.
    async fn routed(
        &self,
        router: &ProxyRouter,
        mut request: RequestMap,
        key: &UserAPIKeyAuth,
    ) -> Result<Json, RouterError> {
        let group = match request
            .get("search_tool_name")
            .or_else(|| request.get(MODEL))
        {
            Some(Json::Text(name)) if !name.is_empty() => name.clone(),
            None | Some(_) => {
                return Err(RouterError::from(
                    SearchToolRoutingError::NameRequired.to_string(),
                ));
            }
        };
        let authorized = request
            .contains_key("search_tool_name")
            .then(|| group.clone());
        request.insert(MODEL.to_owned(), Json::Text(group.clone()));
        update_kwargs_before_fallbacks(&mut request, &group, &router.aliases, "litellm_metadata")
            .map_err(|error| RouterError::from(error.class()))?;
        let caller = Arc::new(key.clone());
        let run = self.fallback_run(request, Arc::clone(&caller));
        let attempt = ToolAttempt {
            provider: ToolProvider {
                caller,
                authorized,
                teams: Arc::clone(&self.teams),
                client: Arc::clone(&self.client),
            },
            tools: Arc::clone(&router.search_tools),
        };
        let fallbacks = &self.completion.parts.fallbacks;
        let answer = fallbacks.run(Box::new(run), Arc::new(attempt)).await?;
        let AsyncAnswer::Response(mut body) = answer else {
            return Err(RouterError::from("a search cannot return a stream"));
        };
        if let Json::Object(fields) = body.as_mut() {
            fields.shift_remove("_hidden_params");
        }
        Ok(*body)
    }

    fn fallback_run(&self, request: RequestMap, caller: Arc<UserAPIKeyAuth>) -> FallbackRun {
        let settings = &self.completion.settings;
        let live = self.completion.parts.fallbacks.router_chains();
        let chain = |name: &str, updated: Option<Json>, configured: &Json| {
            request
                .get(name)
                .cloned()
                .or(updated)
                .unwrap_or_else(|| configured.clone())
        };
        FallbackRun {
            fallbacks: chain("fallbacks", live.fallbacks, &settings.fallbacks),
            context_window_fallbacks: chain(
                "context_window_fallbacks",
                live.context_window_fallbacks,
                &settings.context_window_fallbacks,
            ),
            content_policy_fallbacks: chain(
                "content_policy_fallbacks",
                None,
                &settings.content_policy_fallbacks,
            ),
            include_fallback_errors: matches!(
                request.get("include_fallback_errors"),
                Some(Json::Bool(true))
            ),
            caller: Some(caller),
            request,
        }
    }

    pub(super) fn failure(&self, class: &ErrorClass) -> ProxyHookError {
        let metadata = class.metadata();
        let text = |field| match field {
            WireField::Text(value) => Some(value),
            WireField::Null | WireField::Missing(_) => None,
        };
        let error_type = text(metadata.error_type)
            .unwrap_or_else(|| openai_error_type_for(metadata.status_code).to_owned());
        let redactor = &self.client.server.executor.redactor;
        ProxyHookError::from(ProxyException::new(ProxyExceptionInit {
            message: redactor.redact_internal_details(&class_message(class)),
            error_type,
            param: text(metadata.param),
            code: ExceptionCode::Status(i64::from(metadata.status_code)),
            headers: metadata.allowed_response_headers,
            openai_code: metadata.openai_code,
            provider_specific_fields: BTreeMap::new(),
        }))
    }
}

struct ToolAttempt {
    provider: ToolProvider,
    tools: Arc<SearchToolList>,
}

struct ToolProvider {
    caller: Arc<UserAPIKeyAuth>,
    authorized: Option<String>,
    teams: Arc<dyn SearchTeamLookup>,
    client: Arc<SearchClient>,
}

#[async_trait]
impl AsyncAttempt for ToolAttempt {
    async fn call(&self, mut request: RequestMap) -> Result<AsyncAnswer, RouterError> {
        let Some(Json::Text(group)) = request.shift_remove(MODEL) else {
            return Err(RouterError::from(
                SearchToolRoutingError::NameRequired.to_string(),
            ));
        };
        self.provider
            .check_target(&group)
            .await
            .map_err(grant_failure)?;
        let picked = {
            let random = &self.provider.client.server.executor.random;
            let mut rng = random.lock().unwrap_or_else(PoisonError::into_inner);
            select_attempt(&self.tools, &group, &request, &mut *rng)
                .map_err(|error| RouterError::from(error.to_string()))?
        };
        let body = self.provider.client.send(picked).await?;
        Ok(AsyncAnswer::Response(Box::new(body)))
    }
}

#[async_trait]
impl GenericCallExecutor for ToolProvider {
    async fn call(&self, request: GenericRequest) -> Result<GenericOutcome, GenericError> {
        // Search stamps litellm_metadata, while the fallback walk can stamp either bucket on a new hop.
        let metadata = request_metadata(&request.args);
        for bucket in [metadata.litellm_metadata, metadata.metadata] {
            if let Some(name) = bucket.values.model_group {
                self.check_target(&name)
                    .await
                    .map_err(|error| grant_failure(error).class)?;
            }
        }
        let body = self
            .client
            .selected(request.args)
            .await
            .map_err(|error| error.class)?;
        Ok(GenericOutcome::Json(body))
    }
}

// The endpoint already checked the named tool. A model-only call or a fallback can select another one.
impl ToolProvider {
    async fn check_target(&self, name: &str) -> Result<(), SearchGrantError> {
        if self.authorized.as_deref() == Some(name) {
            return Ok(());
        }
        can_key_call_search_tool(name, &self.caller).map_err(SearchGrantError::Denied)?;
        if let Some(id) = team_id(&self.caller).filter(|value| !value.is_empty()) {
            let team = self
                .teams
                .team_object(id)
                .await
                .map_err(SearchGrantError::Team)?;
            can_team_call_search_tool(name, Some(&team.team)).map_err(SearchGrantError::Denied)?;
        }
        Ok(())
    }
}
