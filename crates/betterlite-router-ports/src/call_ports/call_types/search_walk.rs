use async_trait::async_trait;
use betterlite_error::error::{ErrorClass, ErrorContext, class_message};
use betterlite_router::fallback_attempts::hops::{HopRequest, HopSource};
use betterlite_router::retry_policy::eligibility::Availability;
use betterlite_router::router_core::error::RoutingError;
use betterlite_router::router_core::headers::Response;
use betterlite_router::router_predicates::JsonMap;
use betterlite_router::router_predicates::mock_testing::raise_mock_rate_limit;
use betterlite_router::routing_retries::attempt::{
    AttemptDispatch, AttemptFailure, AttemptRequest, ProviderFailure,
};
use betterlite_router::search_tool_routing::attempt::{SearchCall as _, select_attempt};
use betterlite_router::search_tool_routing::entry::SearchToolList;
use betterlite_router::search_tool_routing::error::SearchToolRoutingError;
use rand::Rng;
use std::sync::Arc;

use super::search::ToolCall;

// The engine's hop source for search: it owns the tool list and the call handle, so no lifetime ties the source to
// the request and the engine's future stays Send inside the async trait.
pub(super) struct SearchSource {
    pub(super) list: Arc<SearchToolList>,
    pub(super) search: Arc<ToolCall>,
}

impl HopSource for SearchSource {
    type Dispatch<'hop>
        = SearchDispatch<'hop>
    where
        Self: 'hop;

    fn dispatch<'hop>(&'hop mut self, hop: &'hop HopRequest) -> Self::Dispatch<'hop> {
        SearchDispatch {
            source: self,
            model_group: hop.model_group.clone(),
            request: hop.request.clone(),
        }
    }

    fn model_group_size(&self, model_group: &str) -> usize {
        tool_count(&self.list, model_group)
    }
}

// One hop: every attempt re-reads the list and picks a tool again, as the helper does per call.
pub(super) struct SearchDispatch<'hop> {
    source: &'hop SearchSource,
    model_group: String,
    request: JsonMap,
}

fn tool_count(list: &SearchToolList, group: &str) -> usize {
    let Ok(found) = list.matching(group) else {
        return 0;
    };
    found.len()
}

// A raised ValueError answers like a plain Exception: one failure the retry check reads without a status.
fn selection_failure(reason: &SearchToolRoutingError) -> AttemptFailure {
    let context = ErrorContext {
        message: reason.to_string(),
        model: None,
        provider: None,
        max_retries: None,
        num_retries: None,
        body_type: None,
        body_param: None,
        body_code: None,
    };
    let class = ErrorClass::Unclassified(Box::new(context));
    let provider = ProviderFailure {
        error: class,
        deployment_id: None,
        deployment_num_retries: None,
        retry_after: None,
    };
    AttemptFailure::Provider(Box::new(provider))
}

// The helper's logger.error, which names the tool and never one of its credentials.
fn reported_failure(name: &str, error: ErrorClass) -> AttemptFailure {
    let message = class_message(&error);
    tracing::error!(
        "Error in SearchAPIRouter.async_search_with_fallbacks_helper for {name}: {message}"
    );
    let provider = ProviderFailure {
        error,
        deployment_id: None,
        deployment_num_retries: None,
        retry_after: None,
    };
    AttemptFailure::Provider(Box::new(provider))
}

#[async_trait]
impl AttemptDispatch for SearchDispatch<'_> {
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
        let mut params = self.request.clone();
        params.shift_remove("model");
        let picked = select_attempt(&self.source.list, &self.model_group, &params, random)
            .map_err(|reason| selection_failure(&reason))?;
        let called = self.source.search.call(picked).await;
        called.map_err(|error| reported_failure(&self.model_group, error))
    }

    // _async_get_healthy_deployments finds no deployment for a search tool name, so the count is the tools
    async fn availability(&mut self) -> Result<Availability, RoutingError> {
        let count = tool_count(&self.source.list, &self.model_group);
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
