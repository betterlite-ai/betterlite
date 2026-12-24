use crate::call_ports::chains::ProviderTables;
use crate::call_ports::errors::{fallback_error, router_from_generic};
use crate::completion_ports::fallbacks::FallbacksConfig;
use crate::router_source::RouterSource;
use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::{Settings, chains::FallbackChainEntry};
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::engine::{
    ChainHop, FailedHop, FallbackRun, FallbackSuccessors, RetrySettings, Walk,
    attempts::run_async_fallback,
};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_plans::chains::resolve_for_lookup_groups;
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request,
};
use betterlite_router::router_core::headers::Response;
use betterlite_router::routing_timeouts::plan::{DeploymentTimeouts, RequestTimeouts, TimeoutPlan};
use betterlite_router::search_tool_routing::attempt::{SearchAttempt, SearchCall};
use betterlite_router::search_tool_routing::error::SearchRunError;
use betterlite_router::search_tool_routing::run::{SearchRoute, run_search_with_fallbacks};
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest, error::GenericError};
use betterlite_sdk::router_call_types::ports::{Answer, Executor, Search};
use betterlite_sdk::router_completion::RouterSettings;
use rand::rngs::{StdRng, SysRng};
use rand::{Rng, SeedableRng as _};
use secrecy::ExposeSecret as _;
use std::sync::Arc;
use std::time::Instant;

pub(super) struct SearchAdapter {
    pub(super) source: Arc<dyn RouterSource>,
    pub(super) settings: Arc<RouterSettings>,
    pub(super) config: Arc<FallbacksConfig>,
}
type Chain = Option<Vec<FallbackChainEntry>>;
struct Successors {
    ordinary: Chain,
    window: Chain,
    policy: Chain,
}
impl SearchAdapter {
    fn plans(&self, args: &RequestMap) -> Result<(Settings, Successors), GenericError> {
        let base = &self.settings;
        let chain = |key: &str, default: &Json| {
            serde_json::to_vec(args.get(key).unwrap_or(default))
                .and_then(|wire| serde_json::from_slice::<Chain>(&wire))
                .map_err(|error| {
                    let field = format!("{key} ({error})");
                    let expected = "a fallback list";
                    fallback_error(FallbackError::InvalidField { field, expected }).class
                })
        };
        let plans = Successors {
            ordinary: chain("fallbacks", &base.fallbacks)?,
            window: chain("context_window_fallbacks", &base.context_window_fallbacks)?,
            policy: chain("content_policy_fallbacks", &base.content_policy_fallbacks)?,
        };
        let settings = Settings {
            fallbacks: plans.ordinary.clone().unwrap_or_default(),
            context_window_fallbacks: plans.window.clone().unwrap_or_default(),
            content_policy_fallbacks: plans.policy.clone().unwrap_or_default(),
            max_fallbacks: self.config.max_fallbacks,
            expose_router_debug_in_errors: base.expose_router_debug_in_errors,
        };
        Ok((settings, plans))
    }
}

#[async_trait]
impl Search for SearchAdapter {
    async fn search(&self, request: GenericRequest, executor: Executor) -> Answer {
        let router = self.source.current()?;
        let tables = ProviderTables::new(&router);
        let config = &self.config;
        let timeouts = RequestTimeouts::default();
        let deployment = DeploymentTimeouts::default();
        let plan = TimeoutPlan::new(Instant::now(), &config.timeouts, &timeouts, &deployment)
            .map_err(|error| fallback_error(FallbackError::from(error)).class)?;
        let (settings, plans) = self.plans(&request.args)?;
        let run = FallbackRun {
            settings: &settings,
            names: &tables.provider_names(),
            retry: RetrySettings {
                router_num_retries: config.num_retries,
                policies: &config.policies,
                backoff: config.backoff,
                plan: &plan,
            },
            access: config.access.as_deref(),
            budget: config.budget.as_deref(),
            observers: &[],
        };
        let route = SearchRoute {
            list: &router.search_tools,
            search: &ToolCall(executor),
            aliases: &router.aliases,
        };
        let mut random =
            StdRng::try_from_rng(&mut SysRng).map_err(|error| plain_error(&error.to_string()))?;
        let mut next = &plans;
        let future = run_search_with_fallbacks(route, request.args, &run, &mut next, &mut random);
        let result = future.await.map_err(|error| match error {
            SearchRunError::Selection(reason) => plain_error(&reason.to_string()),
            SearchRunError::Fallback(reason) => fallback_error(reason).class,
        })?;
        let Response::Object(fields) = result else {
            return Err(GenericError::from(plain_error("missing search result")));
        };
        Ok(GenericOutcome::Json(Json::Object(fields)))
    }
}

struct ToolCall(Executor);
#[async_trait]
impl SearchCall for ToolCall {
    async fn call(&self, picked: SearchAttempt) -> Result<Response, ErrorClass> {
        let mut args = picked.params;
        let provider = Json::Text(picked.search_provider);
        args.insert("search_provider".to_owned(), provider);
        if let Some(key) = picked.api_key {
            let secret = Json::Text(key.expose_secret().to_owned());
            args.insert("api_key".to_owned(), secret);
        }
        if let Some(base) = picked.api_base {
            args.insert("api_base".to_owned(), Json::Text(base));
        }
        let call_type = String::from("asearch");
        let request = GenericRequest { call_type, args };
        let sent = self.0.call(request).await;
        let answer = sent.map_err(|error| router_from_generic(error).class)?;
        let GenericOutcome::Json(Json::Object(fields)) = answer else {
            return Err(plain_error("expected a search object"));
        };
        Ok(Response::Object(fields))
    }
}

#[async_trait]
impl FallbackSuccessors for &Successors {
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
        let lookup = fallback_lookup_groups(&metadata, failed.group.as_deref());
        let plans = *self;
        let resolve = |entries| resolve_for_lookup_groups(entries, &lookup, walk.run.names);
        let class = failed.error.class();
        if fallbacks_disabled_for_request(&metadata, false)
            || matches!(class, ErrorClass::GuardrailRaised(_))
        {
            return Err(failed.error);
        }
        let special = if matches!(class, ErrorClass::ContextWindowExceeded(_)) {
            plans.window.as_deref()
        } else if matches!(class, ErrorClass::ContentPolicyViolation(_)) {
            plans.policy.as_deref()
        } else {
            None
        };
        let entries = plans.ordinary.as_deref().unwrap_or_default();
        let targets = if matches!(entries.first(), Some(FallbackChainEntry::Target(_))) {
            entries
                .iter()
                .filter_map(|entry| match entry {
                    FallbackChainEntry::Target(target) => Some(target),
                    FallbackChainEntry::Group(_) => None,
                })
                .collect()
        } else {
            let Some(found) = resolve(special.unwrap_or(entries)) else {
                return Err(failed.error);
            };
            found.targets
        };
        let chain = targets.as_slice();
        let hop = ChainHop { failed, chain };
        run_async_fallback(source, self, hop, walk, random).await
    }
}
