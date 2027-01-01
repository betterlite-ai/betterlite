use crate::call_ports::chains::ProviderTables;
use crate::call_ports::errors::{fallback_error, router_from_generic};
use crate::completion_ports::fallbacks::FallbacksAdapter;
use async_trait::async_trait;
use betterlite_config::sections::fallback_plans::Settings;
use betterlite_config::sections::fallback_plans::chains::{FallbackChainEntry, FallbackTarget};
use betterlite_error::error::ErrorClass;
use betterlite_models::decisions::Json;
use betterlite_router::fallback_attempts::engine::{
    ChainHop, FailedHop, FallbackSuccessors, Walk, attempts::run_async_fallback,
    run as fallback_run,
};
use betterlite_router::fallback_attempts::error::FallbackError;
use betterlite_router::fallback_attempts::hops::HopSource;
use betterlite_router::fallback_attempts::metadata::request_metadata;
use betterlite_router::fallback_attempts::targets::{
    has_client_fallback_format, update_kwargs_before_fallbacks,
};
use betterlite_router::fallback_plans::chains::{ProviderNames, resolve_for_lookup_groups};
use betterlite_router::fallback_plans::groups::{
    fallback_lookup_groups, fallbacks_disabled_for_request,
};
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_runtime_settings::applied::AppliedSettings;
use betterlite_router::search_tool_routing::attempt::{SearchAttempt, SearchCall};
use betterlite_router::search_tool_routing::error::SearchToolRoutingError;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::call_wrapper::error::plain_error;
use betterlite_sdk::router_call_contract::{GenericOutcome, GenericRequest, error::GenericError};
use betterlite_sdk::router_call_types::ports::{Answer, Executor, Search};
use betterlite_sdk::router_completion::RouterSettings;
use betterlite_sdk::router_completion::types::AttemptScope;
use rand::Rng;
use secrecy::ExposeSecret as _;
use std::sync::Arc;

use super::active_chains;
use super::search_walk::SearchSource;

// async_search_with_fallbacks' metadata_variable_name: a search carries the router bucket under litellm_metadata
const METADATA_KEY: &str = "litellm_metadata";

pub(super) struct SearchAdapter {
    pub(super) walk: FallbacksAdapter,
    pub(super) settings: Arc<RouterSettings>,
}
type Chain = Option<Vec<FallbackChainEntry>>;
struct Successors {
    ordinary: Chain,
    client_format: bool,
    window: Chain,
    policy: Chain,
}
impl Successors {
    fn targets(
        &self,
        class: &ErrorClass,
        lookup: &[&str],
        names: &ProviderNames<'_>,
    ) -> Option<Vec<&FallbackTarget>> {
        let entries = self.ordinary.as_deref().unwrap_or_default();
        if self.client_format {
            let targets = entries.iter().filter_map(|entry| match entry {
                FallbackChainEntry::Target(target) => Some(target),
                FallbackChainEntry::Group(_) => None,
            });
            return Some(targets.collect());
        }
        let special = if matches!(class, ErrorClass::ContextWindowExceeded(_)) {
            self.window.as_deref()
        } else if matches!(class, ErrorClass::ContentPolicyViolation(_)) {
            self.policy.as_deref()
        } else {
            None
        };
        resolve_for_lookup_groups(special.unwrap_or(entries), lookup, names)
            .map(|found| found.targets)
    }
}

impl SearchAdapter {
    fn plans(
        &self,
        args: &RequestMap,
        applied: &AppliedSettings,
    ) -> Result<(Settings, Successors), GenericError> {
        let base = &self.settings;
        let (ordinary, window) = active_chains(applied, base);
        let chain = |key: &str, default: &Json| {
            serde_json::to_vec(args.get(key).unwrap_or(default))
                .and_then(|wire| serde_json::from_slice::<Chain>(&wire))
                .map_err(|error| {
                    let field = format!("{key} ({error})");
                    let expected = "a fallback list";
                    fallback_error(FallbackError::InvalidField { field, expected }).class
                })
        };
        let fallbacks = args.get("fallbacks").unwrap_or(&ordinary);
        let plans = Successors {
            ordinary: chain("fallbacks", &ordinary)?,
            client_format: matches!(fallbacks, Json::List(items) if has_client_fallback_format(Some(items))),
            window: chain("context_window_fallbacks", &window)?,
            policy: chain("content_policy_fallbacks", &base.content_policy_fallbacks)?,
        };
        let settings = Settings {
            fallbacks: plans.ordinary.clone().unwrap_or_default(),
            context_window_fallbacks: plans.window.clone().unwrap_or_default(),
            content_policy_fallbacks: plans.policy.clone().unwrap_or_default(),
            max_fallbacks: self.walk.config.max_fallbacks,
            expose_router_debug_in_errors: base.expose_router_debug_in_errors,
        };
        Ok((settings, plans))
    }
}

// kwargs.get("search_tool_name", kwargs.get("model")): only a missing key falls back, and the name must be text
fn tool_name(args: &RequestMap) -> Result<String, SearchToolRoutingError> {
    let chosen = args.get("search_tool_name").or_else(|| args.get("model"));
    let Some(Json::Text(name)) = chosen else {
        return Err(SearchToolRoutingError::NameRequired);
    };
    if name.is_empty() {
        return Err(SearchToolRoutingError::NameRequired);
    }
    Ok(name.clone())
}

#[async_trait]
impl Search for SearchAdapter {
    async fn search(&self, request: GenericRequest, executor: Executor) -> Answer {
        let walk = &self.walk;
        let router = walk.source.current()?;
        let tables = ProviderTables::new(&router);
        let applied = router.applied_settings();
        let plan = walk.timeout_plan(&applied).map_err(|error| error.class)?;
        let policies = applied.retry_policies(&walk.config.policies);
        let retry = walk.retry_settings(&applied, &policies, &plan);
        let (settings, plans) = self.plans(&request.args, &applied)?;
        let names = tables.provider_names();
        let mut run = walk.engine_run(&settings, &names, retry);
        run.caller = request.caller.as_deref();
        let mut random = (walk.config.calls.random)();
        let mut next = &plans;
        let mut args = request.args;
        let name = tool_name(&args).map_err(|reason| plain_error(&reason.to_string()))?;
        args.insert(String::from("model"), Json::Text(name.clone()));
        let indexes = router.indexes_snapshot();
        update_kwargs_before_fallbacks(&mut args, &name, &indexes.aliases, METADATA_KEY)
            .map_err(|error| fallback_error(error).class)?;
        let available = router.search_tools.tool_names();
        tracing::debug!(
            "Inside SearchAPIRouter.async_search_with_fallbacks() - search_tool_name: {name}, Available Search Tools: {available:?}"
        );
        let scope = AttemptScope {
            logging: request.logging,
            caller: request.caller.clone(),
        };
        let mut source = SearchSource {
            list: Arc::clone(&router.search_tools),
            search: Arc::new(ToolCall(executor, scope)),
        };
        let result = fallback_run(&mut source, &mut next, &mut args, &run, &mut random)
            .await
            .map_err(|error| fallback_error(error).class)?;
        let Response::Object(fields) = result else {
            return Err(GenericError::from(plain_error("missing search result")));
        };
        Ok(GenericOutcome::Json(Json::Object(fields)))
    }
}

pub(super) struct ToolCall(pub(super) Executor, pub(super) AttemptScope);
#[async_trait]
impl SearchCall for ToolCall {
    async fn call(&self, attempt: SearchAttempt) -> Result<Response, ErrorClass> {
        let mut args = attempt.params;
        let provider = Json::Text(attempt.search_provider);
        args.insert("search_provider".to_owned(), provider);
        if let Some(key) = attempt.api_key {
            let secret = Json::Text(key.expose_secret().to_owned());
            args.insert("api_key".to_owned(), secret);
        }
        if let Some(base) = attempt.api_base {
            args.insert("api_base".to_owned(), Json::Text(base));
        }
        let call_type = String::from("asearch");
        let request = GenericRequest {
            call_type,
            args,
            logging: self.1.logging.clone(),
            caller: self.1.caller.clone(),
        };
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
        let class = failed.error.class();
        if fallbacks_disabled_for_request(&metadata, false)
            || matches!(class, ErrorClass::GuardrailRaised(_))
        {
            return Err(failed.error);
        }
        let Some(targets) = plans.targets(&class, &lookup, walk.run.names) else {
            return Err(failed.error);
        };
        let chain = targets.as_slice();
        let hop = ChainHop { failed, chain };
        run_async_fallback(source, self, hop, walk, random).await
    }
}
