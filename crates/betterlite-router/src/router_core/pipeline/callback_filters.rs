use crate::context::{self, RouteStage};
use crate::router_core::candidates::CandidateSet;
use crate::router_core::error::RoutingError;
use crate::router_core::route::RouteContext;
use crate::routing_budgets::BudgetPosition;
use crate::tag_routing::request::tags_from_request_kwargs;

// One CustomLogger.async_filter_deployments the router registers: an affinity stage or the budget filter
#[derive(Clone, Copy)]
enum CallbackFilter {
    Stage(RouteStage),
    Budget,
}

const AFFINITY: CallbackFilter = CallbackFilter::Stage(RouteStage::DeploymentAffinity);
const PROMPT: CallbackFilter = CallbackFilter::Stage(RouteStage::PromptAffinity);

// async_callback_filter_deployments walks litellm.callbacks in order, and a callback's raise stops the route
pub(super) async fn callback_filters(
    context: &RouteContext<'_>,
    mut set: CandidateSet,
) -> Result<CandidateSet, RoutingError> {
    let budget = context.services.routing_budgets();
    let position = budget
        .as_ref()
        .map(|stage| stage.position)
        .unwrap_or_default();
    // the affinity check is registered before prompt caching, and the budget takes the place its listing gives it
    let order = match position {
        BudgetPosition::AfterAffinity => [AFFINITY, PROMPT, CallbackFilter::Budget],
        BudgetPosition::BeforePromptAffinity => [AFFINITY, CallbackFilter::Budget, PROMPT],
        BudgetPosition::BeforeAffinity => [CallbackFilter::Budget, AFFINITY, PROMPT],
    };
    for filter in order {
        set = match (filter, &budget) {
            (CallbackFilter::Stage(stage), _) => context::run(stage, set, context).await?,
            (CallbackFilter::Budget, Some(stage)) => {
                let tags = tags_from_request_kwargs(context.policy.prompt.request_kwargs, None);
                stage.filter.filter(set, &tags).await?
            }
            (CallbackFilter::Budget, None) => set,
        };
    }
    Ok(set)
}
