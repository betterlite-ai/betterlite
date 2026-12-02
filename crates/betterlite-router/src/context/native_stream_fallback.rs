mod tests;

use std::future::{Ready, ready};

use crate::router_core::candidates::CandidateSet;
use crate::router_core::error::RoutingError;
use crate::router_core::route::RouteContext;

// Router._aanthropic_messages_streaming_iterator wraps the selected deployment's response, not the pool
pub(super) const CONFIGURED: bool = true;

// ast-grep-ignore: no-one-line-functions
pub(super) fn apply(
    candidates: CandidateSet,
    _route: &RouteContext<'_>,
) -> Ready<Result<CandidateSet, RoutingError>> {
    ready(Ok(candidates))
}
