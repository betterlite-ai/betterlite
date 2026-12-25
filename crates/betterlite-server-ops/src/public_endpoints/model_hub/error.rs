use betterlite_error::proxy_error_types::common::CommonProxyErrors;
use betterlite_server_management::management_envelopes::ProblemDetail;

use super::ports::CatalogError;

pub(crate) const NO_ROUTER_DETAIL: &str = CommonProxyErrors::NoLlmRouter.as_str();
pub(crate) const LIST_FAILURE_DETAIL: &str = "Failed to list public model groups.";
pub(crate) const FACET_FAILURE_DETAIL: &str = "Failed to list public model group values.";

const PROBLEM_TYPE_BASE: &str = "urn:litellm:error:";

#[derive(Debug, thiserror::Error)]
pub enum ModelHubError {
    #[error("No models configured on proxy")]
    NoRouter,
    #[error(transparent)]
    Catalog(#[from] CatalogError),
}

// The two problem documents the hub answers: LiteLLM's no-llm-router 400 and the shared internal 500.
#[derive(Clone, Copy)]
pub(crate) enum HubProblem<'detail> {
    NoRouter,
    Internal { detail: &'detail str },
}

#[must_use]
pub(crate) fn hub_problem(kind: HubProblem<'_>) -> ProblemDetail {
    let (slug, title, status, detail) = match kind {
        HubProblem::NoRouter => (
            "no-llm-router",
            "No models configured",
            400,
            NO_ROUTER_DETAIL,
        ),
        HubProblem::Internal { detail } => (
            "internal-server-error",
            "Internal server error",
            500,
            detail,
        ),
    };
    ProblemDetail {
        r#type: format!("{PROBLEM_TYPE_BASE}{slug}"),
        title: title.to_owned(),
        status,
        detail: detail.to_owned(),
        allowed: None,
    }
}
