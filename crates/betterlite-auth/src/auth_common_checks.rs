pub mod budgets;
pub mod context;
pub mod denial;
pub mod error;
pub mod model_access;
pub mod post;
pub mod pre;
mod tests;

use self::context::{Collaborators, RequestState};
use self::error::CommonChecksError;

// common_checks: the shared authenticated request policy, in the pinned order, answering true once every step passed
pub async fn run_common_checks(
    request: &mut RequestState<'_>,
    deps: &Collaborators<'_>,
) -> Result<bool, CommonChecksError> {
    let pre = pre::run(request, deps).await?;
    let matched = model_access::run(request, deps, &pre).await?;
    budgets::run(request, deps, &pre, &matched).await?;
    post::run(request, deps, &pre).await?;
    Ok(true)
}
