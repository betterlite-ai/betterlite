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

#[must_use]
pub(crate) fn no_router_problem() -> ProblemDetail {
    ProblemDetail {
        r#type: format!("{PROBLEM_TYPE_BASE}no-llm-router"),
        title: "No models configured".to_owned(),
        status: 400,
        detail: NO_ROUTER_DETAIL.to_owned(),
        allowed: None,
    }
}

#[must_use]
pub(crate) fn internal_problem(detail: &str) -> ProblemDetail {
    ProblemDetail {
        r#type: format!("{PROBLEM_TYPE_BASE}internal-server-error"),
        title: "Internal server error".to_owned(),
        status: 500,
        detail: detail.to_owned(),
        allowed: None,
    }
}
