use super::encrypted_affinity::encrypted_affinity;
use crate::context::{self, RouteStage};
use crate::router_core::candidates::CandidateSet;
use crate::router_core::error::RoutingError;
use crate::router_core::route::RouteContext;
use crate::routing_budgets::BudgetPosition;
use crate::tag_routing::request::tags_from_request_kwargs;

// One CustomLogger.async_filter_deployments the router registers: an affinity stage, the encrypted content check or the budget filter
#[derive(Clone, Copy)]
enum CallbackFilter {
    Stage(RouteStage),
    Budget,
    Encrypted,
}

const AFFINITY: CallbackFilter = CallbackFilter::Stage(RouteStage::DeploymentAffinity);
const PROMPT: CallbackFilter = CallbackFilter::Stage(RouteStage::PromptAffinity);

// async_callback_filter_deployments walks litellm.callbacks in order, and a callback's raise stops the route
pub(super) async fn callback_filters(
    context: &RouteContext<'_>,
    group: &str,
    mut set: CandidateSet,
) -> Result<CandidateSet, RoutingError> {
    let budget = context.services.routing_budgets();
    let position = budget
        .as_ref()
        .map(|stage| stage.position)
        .unwrap_or_default();
    // affinity is registered before prompt caching, the budget sits where it is listed, and _add_encrypted_content_affinity_check puts its check just before affinity
    let order = match position {
        BudgetPosition::AfterAffinity => [
            CallbackFilter::Encrypted,
            AFFINITY,
            PROMPT,
            CallbackFilter::Budget,
        ],
        BudgetPosition::BeforePromptAffinity => [
            CallbackFilter::Encrypted,
            AFFINITY,
            CallbackFilter::Budget,
            PROMPT,
        ],
        BudgetPosition::BeforeAffinity => [
            CallbackFilter::Budget,
            CallbackFilter::Encrypted,
            AFFINITY,
            PROMPT,
        ],
    };
    for filter in order {
        set = match (filter, &budget) {
            (CallbackFilter::Stage(stage), _) => context::run(stage, set, context).await?,
            (CallbackFilter::Budget, Some(stage)) => {
                let tags = tags_from_request_kwargs(context.policy.prompt.request_kwargs, None);
                stage.filter.filter(set, &tags).await?
            }
            (CallbackFilter::Budget, None) => set,
            (CallbackFilter::Encrypted, _) => encrypted_affinity(context, group, set)?,
        };
    }
    Ok(set)
}
