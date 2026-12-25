use thiserror::Error;

use crate::deployment_affinity::error::DeploymentAffinityError;
use crate::deployment_catalog::error::CatalogLookupError;
use crate::least_busy::error::LeastBusyError;
use crate::prompt_affinity::service::PromptAffinityError;
use crate::responses_affinity::error::AffinityError;
use crate::router_core::no_deployment::NoDeployment;
use crate::router_core::services::Cancelled;
use crate::routing_budgets::BudgetExceeded;
use crate::simple_shuffle::error::ShuffleError;
use crate::static_eligibility::error::EligibilityError;
use crate::tag_routing::error::TagRoutingError;

// Every way the route pipeline stops before it hands a deployment to the caller.
#[derive(Debug, Error)]
pub enum RoutingError {
    #[error(transparent)]
    Catalog(#[from] CatalogLookupError),
    #[error(transparent)]
    Eligibility(#[from] EligibilityError),
    #[error(transparent)]
    NoDeployment(#[from] NoDeployment),
    // a strategy or stage another task owns answers this until that task lands
    #[error("the {entry} routing entry is not built")]
    NotBuilt { entry: &'static str },
    // a caller cancelled the request, which LiteLLM lets through the callback filter untouched
    #[error("the request was cancelled before a deployment was selected")]
    Cancelled,
    // the prompt caching check raises a prefix it cannot read, as async_callback_filter_deployments does
    #[error(transparent)]
    PromptAffinity(#[from] PromptAffinityError),
    // the affinity check names a request field it cannot read, as async_callback_filter_deployments does
    #[error(transparent)]
    DeploymentAffinity(#[from] DeploymentAffinityError),
    // the encrypted content affinity check cannot assign into the request's litellm_metadata or reads a stale catalog row
    #[error(transparent)]
    ResponsesAffinity(#[from] AffinityError),
    #[error("the deployments cannot be weighed for a simple-shuffle pick")]
    Shuffle {
        #[from]
        source: ShuffleError,
    },
    // _metric_weight's TypeError: a litellm_params weight that is not a number names its field
    #[error("Deployment {field} must be numeric")]
    Metric { field: &'static str },
    // the in-flight counts the least-busy strategy reads could not answer
    #[error(transparent)]
    LeastBusy(#[from] LeastBusyError),
    // the tag policy keeps no healthy deployment for the request's tags
    #[error(transparent)]
    TagRouting(#[from] TagRoutingError),
    // the budget callback raises a bare ValueError once every deployment left crossed a provider, deployment or tag budget
    #[error(transparent)]
    Budget(#[from] BudgetExceeded),
}

impl RoutingError {
    // the entry an unbuilt strategy or stage names, which the stub tests assert
    #[must_use]
    pub const fn unbuilt_entry(&self) -> Option<&'static str> {
        match self {
            Self::NotBuilt { entry } => Some(entry),
            Self::Catalog(_)
            | Self::Eligibility(_)
            | Self::NoDeployment(_)
            | Self::Cancelled
            | Self::PromptAffinity(_)
            | Self::DeploymentAffinity(_)
            | Self::ResponsesAffinity(_)
            | Self::Shuffle { .. }
            | Self::Metric { .. }
            | Self::LeastBusy(_)
            | Self::TagRouting(_)
            | Self::Budget(_) => None,
        }
    }
}

impl From<Cancelled> for RoutingError {
    fn from(_cancelled: Cancelled) -> Self {
        Self::Cancelled
    }
}
