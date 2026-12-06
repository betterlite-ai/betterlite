use crate::model_deprecation::types::{DEFAULT_DEPRECATION_WARN_DAYS, ModelDeprecationResponse};

// collect_model_deprecations with the router already read: the route hands the window straight to it.
pub trait DeprecationSource: Send + Sync {
    fn collect(&self, warn_within_days: i32) -> ModelDeprecationResponse;
}

// model_deprecations: warn_within_days defaults to 30 and the route adds no visibility filter or admin check.
#[must_use]
pub fn deprecations(
    source: &dyn DeprecationSource,
    requested: Option<i32>,
) -> ModelDeprecationResponse {
    source.collect(requested.unwrap_or(DEFAULT_DEPRECATION_WARN_DAYS))
}
