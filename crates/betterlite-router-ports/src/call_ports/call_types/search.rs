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

impl SearchAdapter {
    fn plans(&self, args: &RequestMap) -> Result<Settings, GenericError> {
        let base = &self.settings;
        let chain = |key: &str, default: &Json| {
            serde_json::to_vec(args.get(key).unwrap_or(default))
                .and_then(|wire| serde_json::from_slice::<Option<Vec<FallbackChainEntry>>>(&wire))
                .map(Option::unwrap_or_default)
                .map_err(|error| {
                    fallback_error(FallbackError::InvalidField {
                        field: format!("{key} ({error})"),
                        expected: "a fallback list",
                    })
                    .class
                })
        };
        let window = chain("context_window_fallbacks", &base.context_window_fallbacks);
        let policy = chain("content_policy_fallbacks", &base.content_policy_fallbacks);
        Ok(Settings {
            fallbacks: chain("fallbacks", &base.fallbacks)?,
            context_window_fallbacks: window?,
            content_policy_fallbacks: policy?,
            max_fallbacks: self.config.max_fallbacks,
            expose_router_debug_in_errors: base.expose_router_debug_in_errors,
        })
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
        let run = FallbackRun {
            settings: &self.plans(&request.args)?,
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
        let mut next = Successors;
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
        let key = picked
            .api_key
            .map(|secret| secret.expose_secret().to_owned());
        let provider = Some(picked.search_provider);
        for (name, value) in [
            ("search_provider", provider),
            ("api_key", key),
            ("api_base", picked.api_base),
        ] {
            if let Some(text) = value {
                args.insert(name.to_owned(), Json::Text(text));
            }
        }
        let request = GenericRequest {
            call_type: "asearch".to_owned(),
            args,
        };
        let sent = self.0.call(request).await;
        let answer = sent.map_err(|error| router_from_generic(error).class)?;
        let GenericOutcome::Json(Json::Object(fields)) = answer else {
            return Err(plain_error("expected a search object"));
        };
        Ok(Response::Object(fields))
    }
}

struct Successors;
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
        if fallbacks_disabled_for_request(&metadata, false) {
            return Err(failed.error);
        }
        let lookup = fallback_lookup_groups(&metadata, failed.group.as_deref());
        let plans = walk.run.settings;
        let resolve = |entries| resolve_for_lookup_groups(entries, &lookup, walk.run.names);
        let class = failed.error.class();
        if matches!(class, ErrorClass::GuardrailRaised(_)) {
            return Err(failed.error);
        }
        let special = if matches!(class, ErrorClass::ContextWindowExceeded(_)) {
            &plans.context_window_fallbacks
        } else if matches!(class, ErrorClass::ContentPolicyViolation(_)) {
            &plans.content_policy_fallbacks
        } else {
            &plans.fallbacks
        };
        let entries = &plans.fallbacks;
        let targets = if matches!(entries.first(), Some(FallbackChainEntry::Target(_))) {
            entries
                .iter()
                .filter_map(|entry| match entry {
                    FallbackChainEntry::Target(target) => Some(target),
                    FallbackChainEntry::Group(_) => None,
                })
                .collect()
        } else {
            let selected = if special.is_empty() { entries } else { special };
            resolve(selected).map_or_else(Vec::new, |found| found.targets)
        };
        let chain = targets.as_slice();
        let hop = ChainHop { failed, chain };
        run_async_fallback(source, self, hop, walk, random).await
    }
}
