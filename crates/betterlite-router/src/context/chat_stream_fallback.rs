mod tests;

use std::future::{Ready, ready};

use crate::router_core::candidates::CandidateSet;
use crate::router_core::error::RoutingError;
use crate::router_core::route::RouteContext;

// Router._acompletion_streaming_iterator wraps the provider call after it fails rather than narrowing the pool, so the stage runs and hands the pool through
pub(super) const CONFIGURED: bool = true;

pub(super) fn apply(
    candidates: CandidateSet,
    _route: &RouteContext<'_>,
) -> Ready<Result<CandidateSet, RoutingError>> {
    ready(Ok(candidates))
}
