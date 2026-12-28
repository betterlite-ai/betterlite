mod user;

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};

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
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
use betterlite_router::search_tool_routing::attempt::select_attempt;
use betterlite_router::search_tool_routing::entry::SearchToolList;
use betterlite_router::search_tool_routing::error::SearchToolRoutingError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{
    AsyncAnswer, AsyncAttempt, FallbackRun, RouterError,
};
use betterlite_server_ops::search_call_routes::ports::SearchTeamLookup;

use super::access::{SearchGrantError, grant_failure};
use super::pipeline::SearchSteps;
use super::provider::SearchClient;
use crate::app::inference::google_sdk_call::converted;
use crate::app::inference::user_router::{UserRouter, take_user_config};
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
            return user::search(self, config, args, key).await;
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
                self.routed(&router, request, key, None).await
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

    // Search uses the shared retry and fallback walk, with a tool pick in place of a model deployment pick.
    async fn routed(
        &self,
        router: &ProxyRouter,
        mut request: RequestMap,
        key: &UserAPIKeyAuth,
        user: Option<&UserRouter>,
    ) -> Result<Json, RouterError> {
        let authorized = prepare_tool(router, &mut request)?;
        let caller = Arc::new(key.clone());
        let (completion, fallbacks) = match user {
            Some(router_calls) => (
                &router_calls.calls.completion,
                &router_calls.search_fallbacks,
            ),
            None => (&self.completion, &self.completion.parts.fallbacks),
        };
        let attempt = Arc::new(ToolAttempt {
            provider: ToolProvider {
                caller: Arc::clone(&caller),
                authorized,
                teams: Arc::clone(&self.teams),
                client: Arc::clone(&self.client),
            },
            tools: Arc::clone(&router.search_tools),
            user: user.map(|owner| user::SearchHop {
                search: Arc::clone(&owner.calls.call_types.search),
                denial: Mutex::default(),
            }),
        });
        let run = Self::fallback_run(completion, request, caller);
        let answer = fallbacks
            .run(Box::new(run), Arc::<ToolAttempt>::clone(&attempt))
            .await
            .map_err(|error| match &attempt.user {
                Some(hop) => RouterError::from(hop.exhausted(error.class)),
                None => error,
            })?;
        let AsyncAnswer::Response(mut body) = answer else {
            return Err(RouterError::from("a search cannot return a stream"));
        };
        if let Json::Object(fields) = body.as_mut() {
            fields.shift_remove("_hidden_params");
        }
        Ok(*body)
    }

    fn fallback_run(
        completion: &RouterCompletion,
        request: RequestMap,
        caller: Arc<UserAPIKeyAuth>,
    ) -> FallbackRun {
        let settings = &completion.settings;
        let live = completion.parts.fallbacks.router_chains();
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

fn prepare_tool(
    router: &ProxyRouter,
    request: &mut RequestMap,
) -> Result<Option<String>, RouterError> {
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
    request.insert(MODEL.to_owned(), Json::Text(group.clone()));
    update_kwargs_before_fallbacks(request, &group, &router.aliases, "litellm_metadata")
        .map_err(|error| RouterError::from(error.class()))?;
    Ok(request.contains_key("search_tool_name").then_some(group))
}

struct ToolAttempt {
    provider: ToolProvider,
    tools: Arc<SearchToolList>,
    user: Option<user::SearchHop>,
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
        let Some(Json::Text(group)) = request.get(MODEL) else {
            return Err(RouterError::from(
                SearchToolRoutingError::NameRequired.to_string(),
            ));
        };
        let grant = self
            .provider
            .check_target(group)
            .await
            .map_err(grant_failure);
        if let Some(hop) = &self.user {
            let denial = grant.as_ref().err().map(|error| error.class.clone());
            *hop.denial.lock().unwrap_or_else(PoisonError::into_inner) = denial;
            grant?;
            let caller = Some(Arc::clone(&self.provider.caller));
            let executor = Arc::<SearchClient>::clone(&self.provider.client);
            return hop.run(request, caller, executor).await;
        }
        grant?;
        let name = group.clone();
        request.shift_remove(MODEL);
        let picked = {
            let random = &self.provider.client.server.executor.random;
            let mut rng = random.lock().unwrap_or_else(PoisonError::into_inner);
            select_attempt(&self.tools, &name, &request, &mut *rng)
                .map_err(|error| RouterError::from(error.to_string()))?
        };
        let body = self.provider.client.send(picked).await?;
        Ok(AsyncAnswer::Response(Box::new(body)))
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
