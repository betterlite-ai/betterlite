mod user;

use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use async_trait::async_trait;
use betterlite_auth::auth_resource_grants::search::{
    can_key_call_search_tool, can_team_call_search_tool,
};
use betterlite_auth::auth_team_lookup::error::Detail;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::resolved_key::auth::readers::team_id;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_error::envelope::WireField;
use betterlite_error::error::details::{ApiDetails, ResponseDetails};
use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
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

use super::access::SearchGrantError;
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
        let authorized = prepare_tool(router, &mut request, user.is_some())?;
        let provider = ToolProvider {
            caller: Arc::new(key.clone()),
            authorized,
            teams: Arc::clone(&self.teams),
            client: Arc::clone(&self.client),
        };
        let completion = user.map_or(self.completion.as_ref(), |owner| {
            owner.calls.completion.as_ref()
        });
        let run = Self::fallback_run(completion, request, Arc::clone(&provider.caller));
        let answer = if let Some(owner) = user {
            user::run(owner, provider, run).await?
        } else {
            let attempt = Arc::new(ToolAttempt {
                provider,
                tools: Arc::clone(&router.search_tools),
            });
            let fallbacks = &completion.parts.fallbacks;
            fallbacks.run(Box::new(run), attempt).await?
        };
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
    user_router: bool,
) -> Result<Option<String>, RouterError> {
    let group = match request
        .get("search_tool_name")
        .or_else(|| request.get(MODEL))
    {
        Some(Json::Text(name)) if !name.is_empty() => name.clone(),
        None | Some(_) => {
            let message = SearchToolRoutingError::NameRequired.to_string();
            if user_router {
                let details = ResponseDetails::for_provider(message, None, "");
                return Err(RouterError::from(ErrorClass::BadRequest(Box::new(details))));
            }
            return Err(RouterError::from(message));
        }
    };
    let named = request.contains_key("search_tool_name");
    request.insert(MODEL.to_owned(), Json::Text(group.clone()));
    let indexes = router.indexes_snapshot();
    update_kwargs_before_fallbacks(request, &group, &indexes.aliases, "litellm_metadata")
        .map_err(|error| RouterError::from(error.class()))?;
    Ok(named.then_some(group))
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

// Router attempts carry typed API errors. Keep the lookup's HTTP status and the detail the proxy would send.
fn grant_failure(error: SearchGrantError) -> RouterError {
    let (status, message, body_type, body_param) = match error {
        SearchGrantError::Denied(denial) => {
            (403, denial.message, Some(denial.error_type), denial.param)
        }
        SearchGrantError::Team(source) => {
            let (status, kind) = source.http().unwrap_or((500, Detail::Text));
            let message = match kind {
                Detail::Error => {
                    let detail = BTreeMap::from([("error", source.to_string())]);
                    match serde_json::to_string(&detail) {
                        Ok(encoded) => encoded,
                        Err(failure) => return RouterError::from(failure),
                    }
                }
                Detail::Text => source.to_string(),
            };
            (status, message, None, None)
        }
    };
    let context = ErrorContext {
        message,
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type,
        body_param,
        body_code: None,
    };
    RouterError::from(ErrorClass::Api(Box::new(ApiDetails { context, status })))
}
