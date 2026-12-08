use crate::model_deprecation::types::{DEFAULT_DEPRECATION_WARN_DAYS, ModelDeprecationResponse};

// collect_model_deprecations with the router already read: the route hands the window straight to it.
pub trait DeprecationSource: Send + Sync {
    fn collect(&self, warn_within_days: i32) -> ModelDeprecationResponse;
}

#[must_use]
// ast-grep-ignore: no-one-line-functions - model_deprecations defaults warn_within_days to 30 and adds no visibility or admin check; the named behavior test reads this line
pub fn deprecations(
    source: &dyn DeprecationSource,
    requested: Option<i32>,
) -> ModelDeprecationResponse {
    source.collect(requested.unwrap_or(DEFAULT_DEPRECATION_WARN_DAYS))
}
