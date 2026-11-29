use std::fmt::Display;

use async_trait::async_trait;
use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
use betterlite_models::decisions::Json;
use rand::{Rng, RngExt as _};
use secrecy::SecretString;

use crate::fallback_attempts::hops::{HopRequest, HopSource};
use crate::retry_policy::eligibility::Availability;
use crate::router_core::error::RoutingError;
use crate::router_core::headers::Response;
use crate::router_predicates::JsonMap;
use crate::router_predicates::mock_testing::raise_mock_rate_limit;
use crate::routing_retries::attempt::{
    AttemptDispatch, AttemptFailure, AttemptRequest, ProviderFailure,
};
use crate::search_tool_routing::entry::{SearchToolEntry, SearchToolList};
use crate::search_tool_routing::error::SearchToolRoutingError;

// async_search_with_fallbacks_helper's protected_params: the tool's own credentials never come from the call
const PROTECTED_PARAMS: [&str; 3] = ["search_provider", "api_key", "api_base"];

// One picked search tool: the provider it routes to, its credentials and the parameters the search sees.
#[derive(Debug)]
pub struct SearchAttempt {
    pub search_provider: String,
    pub api_key: Option<SecretString>,
    pub api_base: Option<String>,
    pub params: JsonMap,
}

// The caller's search function (litellm.asearch), passed in since this crate cannot reach betterlite-core.
#[async_trait]
pub trait SearchCall: Send + Sync {
    async fn call(&self, attempt: SearchAttempt) -> Result<Response, ErrorClass>;
}

// async_search_with_fallbacks_helper: one uniform pick among the matching tools, then its credentials and params.
pub fn select_attempt<R>(
    list: &SearchToolList,
    name: &str,
    call_params: &JsonMap,
    random: &mut R,
) -> Result<SearchAttempt, SearchToolRoutingError>
where
    R: Rng + ?Sized,
{
    let matching = matching_or_reported(list, name)?;
    let picked = pick_or_reported(&matching, name, random)?;
    let search_provider = provider_or_reported(picked, name)?;
    tracing::debug!("Selected search tool with provider: {search_provider}");
    Ok(SearchAttempt {
        search_provider: search_provider.to_owned(),
        api_key: picked.litellm_params.api_key.clone(),
        api_base: picked.litellm_params.api_base.clone(),
        params: merged_params(&picked.litellm_params.extra, call_params),
    })
}

fn matching_or_reported(
    list: &SearchToolList,
    name: &str,
) -> Result<Vec<SearchToolEntry>, SearchToolRoutingError> {
    list.matching(name).map_err(|error| {
        report_helper_error(name, &error);
        error
    })
}

// random.choice(search_tools): the tool at the drawn index, without weights or per-tool state
fn pick_or_reported<'tools, R>(
    matching: &'tools [SearchToolEntry],
    name: &str,
    random: &mut R,
) -> Result<&'tools SearchToolEntry, SearchToolRoutingError>
where
    R: Rng + ?Sized,
{
    let index = random.random_range(0..matching.len());
    let Some(picked) = matching.get(index) else {
        let error = SearchToolRoutingError::NotFound {
            name: name.to_owned(),
        };
        report_helper_error(name, &error);
        return Err(error);
    };
    Ok(picked)
}

fn provider_or_reported<'entry>(
    entry: &'entry SearchToolEntry,
    name: &str,
) -> Result<&'entry str, SearchToolRoutingError> {
    match entry.litellm_params.search_provider.as_deref() {
        Some(provider) if !provider.is_empty() => Ok(provider),
        None | Some(_) => {
            let error = SearchToolRoutingError::ProviderMissing {
                name: name.to_owned(),
            };
            report_helper_error(name, &error);
            Err(error)
        }
    }
}

// The tool's parameters first, then the caller's over them; credentials and nulls never join the map.
fn merged_params(extra: &JsonMap, call_params: &JsonMap) -> JsonMap {
    let mut params = JsonMap::new();
    for (key, value) in extra.iter().chain(call_params) {
        if PROTECTED_PARAMS.contains(&key.as_str()) || matches!(value, Json::Null) {
            continue;
        }
        params.insert(key.clone(), value.clone());
    }
    params
}

// The helper's logger.error, which names the tool and never one of its credentials.
fn report_helper_error(name: &str, error: &dyn Display) {
    tracing::error!(
        "Error in SearchAPIRouter.async_search_with_fallbacks_helper for {name}: {error}"
    );
}

// The engine's hop source for search: the list and the caller's function, read again for every hop.
pub(crate) struct SearchSource<'route, F: ?Sized> {
    pub(crate) list: &'route SearchToolList,
    pub(crate) search: &'route F,
}

impl<F> HopSource for SearchSource<'_, F>
where
    F: SearchCall + Sync + ?Sized,
{
    type Dispatch<'hop>
        = SearchDispatch<'hop, F>
    where
        Self: 'hop;

    fn dispatch<'hop>(&'hop mut self, hop: &'hop HopRequest) -> Self::Dispatch<'hop> {
        SearchDispatch {
            list: self.list,
            search: self.search,
            model_group: hop.model_group.clone(),
            request: hop.request.clone(),
        }
    }

    fn model_group_size(&self, model_group: &str) -> usize {
        matching_count(self.list, model_group)
    }
}

// One hop: every attempt re-reads the list and picks a tool again, as the helper does per call.
pub(crate) struct SearchDispatch<'hop, F: ?Sized> {
    list: &'hop SearchToolList,
    search: &'hop F,
    model_group: String,
    request: JsonMap,
}

#[async_trait]
impl<F> AttemptDispatch for SearchDispatch<'_, F>
where
    F: SearchCall + Sync + ?Sized,
{
    type Response = Response;

    async fn attempt<R>(
        &mut self,
        _request: AttemptRequest<'_>,
        random: &mut R,
    ) -> Result<Response, AttemptFailure>
    where
        R: Rng + Send,
    {
        // the helper takes model as its own argument, so the search function never sees it as a param
        let mut call_params = self.request.clone();
        call_params.shift_remove("model");
        let attempt = match select_attempt(self.list, &self.model_group, &call_params, random) {
            Ok(attempt) => attempt,
            Err(error) => return Err(provider_failure(unclassified(&error))),
        };
        match self.search.call(attempt).await {
            Ok(response) => Ok(response),
            Err(error) => {
                let message = class_message(&error);
                report_helper_error(&self.model_group, &message);
                Err(provider_failure(error))
            }
        }
    }

    // _async_get_healthy_deployments finds no deployment for a search tool name, so the count is the tools
    async fn availability(&mut self) -> Result<Availability, RoutingError> {
        let count = matching_count(self.list, &self.model_group);
        Ok(Availability {
            healthy_deployments: count,
            all_deployments: count,
            context_window_fallbacks: None,
            content_policy_fallbacks: None,
            regular_fallbacks: None,
        })
    }

    fn mock_rate_limit(&mut self, model_group: &str) -> Result<(), ErrorClass> {
        raise_mock_rate_limit(&mut self.request, Some(model_group), &[])
    }
}

fn matching_count(list: &SearchToolList, name: &str) -> usize {
    match list.matching(name) {
        Ok(tools) => tools.len(),
        Err(_) => 0,
    }
}

// A raised ValueError answers like a plain Exception: one failure the retry check reads without a status.
fn unclassified(error: &dyn Display) -> ErrorClass {
    ErrorClass::Unclassified(Box::new(ErrorContext {
        message: error.to_string(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    }))
}

// The failure one search call leaves: no deployment id, no per-deployment retries and no Retry-After.
fn provider_failure(error: ErrorClass) -> AttemptFailure {
    AttemptFailure::Provider(Box::new(ProviderFailure {
        error,
        deployment_id: None,
        deployment_num_retries: None,
        retry_after: None,
    }))
}
