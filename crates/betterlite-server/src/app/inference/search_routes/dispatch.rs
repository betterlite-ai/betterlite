mod user;

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::vector_index_admin::auth_is_proxy_admin;
use betterlite_config::sections::fallback_plans::Settings;
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_error::envelope::WireField;
use betterlite_error::error::{ErrorClass, class_message};
use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};
use betterlite_models::decisions::Json;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::fallback_attempts::engine::{
    ChainHop, FailedHop, FallbackSuccessors, Walk, attempts::run_async_fallback,
};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_attempts::targets::update_kwargs_before_fallbacks;
use betterlite_router::fallback_plans::chains::{ProviderNames, resolve_for_lookup_groups};
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request,
};
use betterlite_router::router_core::headers::Response;
use betterlite_router::search_tool_routing::error::SearchToolRoutingError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterCompletion;
use betterlite_sdk::router_completion::types::{AsyncAnswer, FallbackRun, RouterError};
use rand::Rng;

use super::pipeline::SearchSteps;
use super::provider::{ToolAttempt, ToolProvider};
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
            | MessagesRoute::UserConfig => return Err(rejected(400, "invalid search destination")),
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
        let provider = ToolProvider {
            caller: Arc::clone(&caller),
            authorized,
            teams: Arc::clone(&self.teams),
            client: Arc::clone(&self.client),
        };
        let answer = if let Some(owner) = user {
            user::walk(owner, router, provider, request).await?
        } else {
            let attempt = Arc::new(ToolAttempt {
                provider,
                tools: Arc::clone(&router.search_tools),
            });
            let run = Self::fallback_run(&self.completion, request, caller);
            let fallbacks = &self.completion.parts.fallbacks;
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

#[derive(Default)]
struct Successors {
    original: Option<ErrorClass>,
}

#[async_trait]
impl FallbackSuccessors for Successors {
    async fn fallback_after_failure<S, R>(
        &mut self,
        source: &mut S,
        walk: &mut Walk<'_, '_>,
        failed: FailedHop<'_>,
        random: &mut R,
    ) -> Result<Response, FallbackError>
    where
        S: HopSource + Send,
        R: Rng + Send,
    {
        let metadata = request_metadata(failed.request);
        let class = user::failure(&failed.error);
        if fallbacks_disabled_for_request(&metadata, false)
            || matches!(class, ErrorClass::GuardrailRaised(_))
        {
            return Err(failed.error);
        }
        let lookup = fallback_lookup_groups(&metadata, failed.group.as_deref());
        let run = walk.run;
        let chain = targets(failed.request, &class, &lookup, run.settings, run.names)?;
        if chain.is_empty() {
            return Err(failed.error);
        }
        // Exhausting the chain reports the failure that started it, including pre-selection errors.
        self.original.get_or_insert(class);
        run_async_fallback(source, self, ChainHop { failed, chain }, walk, random).await
    }
}

fn chain<'plan>(
    request: &RequestMap,
    field: &str,
    configured: &'plan [FallbackChainEntry],
) -> Result<Option<Cow<'plan, [FallbackChainEntry]>>, FallbackError> {
    let Some(value) = request.get(field) else {
        return Ok((!configured.is_empty()).then_some(Cow::Borrowed(configured)));
    };
    serde_json::to_vec(value)
        .and_then(|wire| serde_json::from_slice::<Option<Vec<FallbackChainEntry>>>(&wire))
        .map(|entries| entries.map(Cow::Owned))
        .map_err(|_error| FallbackError::InvalidField {
            field: field.to_owned(),
            expected: "a fallback list",
        })
}

fn targets(
    request: &RequestMap,
    class: &ErrorClass,
    lookup: &[&str],
    settings: &Settings,
    names: &ProviderNames<'_>,
) -> Result<Vec<FallbackTarget>, FallbackError> {
    let ordinary = chain(request, "fallbacks", &settings.fallbacks)?.unwrap_or_default();
    if matches!(ordinary.first(), Some(FallbackChainEntry::Target(_))) {
        return Ok(ordinary
            .iter()
            .filter_map(|entry| match entry {
                FallbackChainEntry::Target(target) => Some(target.clone()),
                FallbackChainEntry::Group(_) => None,
            })
            .collect());
    }
    let special = if matches!(class, ErrorClass::ContextWindowExceeded(_)) {
        chain(
            request,
            "context_window_fallbacks",
            &settings.context_window_fallbacks,
        )?
    } else if matches!(class, ErrorClass::ContentPolicyViolation(_)) {
        chain(
            request,
            "content_policy_fallbacks",
            &settings.content_policy_fallbacks,
        )?
    } else {
        None
    };
    let entries = special.unwrap_or(ordinary);
    let Some(found) = resolve_for_lookup_groups(&entries, lookup, names) else {
        return Ok(Vec::new());
    };
    Ok(found.targets.into_iter().cloned().collect())
}
