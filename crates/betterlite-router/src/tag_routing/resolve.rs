use std::collections::BTreeSet;

use crate::tag_matchers::candidates::{default_tagged, exclude, require_all};
use crate::tag_matchers::selection::TagMatcher;

use super::deployment::TagDeployment;
use super::error::{TagRoutingError, render_tags};

// The constraints one request applies, and the provenance that says what fail-open may discard.
pub struct Constraints<'constraints> {
    pub excluded: &'constraints BTreeSet<String>,
    pub required: &'constraints BTreeSet<String>,
    pub inherited_excluded: Option<BTreeSet<String>>,
    pub inherited_required: Option<BTreeSet<String>>,
    pub confirmed: &'constraints BTreeSet<String>,
    pub model: &'constraints str,
    pub request_tags: &'constraints [String],
}

// _chain_allows_fail_open: only an unknown required tag that hides a narrower answer blocks fail-open.
#[must_use]
pub fn chain_allows_fail_open(
    matcher: &TagMatcher,
    healthy: &[TagDeployment],
    constraints: &Constraints<'_>,
) -> bool {
    if hides_an_answer(matcher, constraints) {
        return false;
    }
    healthy.iter().any(|deployment| deployment.allow_fail_open)
}

fn hides_an_answer(matcher: &TagMatcher, constraints: &Constraints<'_>) -> bool {
    let pool: Vec<usize> = (0..matcher.deployments.len()).collect();
    matcher.unknown_required_hides_answer(
        &pool,
        constraints.excluded,
        constraints.required,
        constraints.confirmed,
    )
}

// _resolve_or_fail_open: the pool when it has an answer, else the trusted default-tagged pool, else the tag error.
pub fn resolve_or_fail_open(
    pool: Vec<usize>,
    matcher: &TagMatcher,
    healthy: &[TagDeployment],
    constraints: &Constraints<'_>,
) -> Result<Vec<usize>, TagRoutingError> {
    if !pool.is_empty() {
        return Ok(pool);
    }
    if chain_allows_fail_open(matcher, healthy, constraints) {
        let trusted = trusted_only_pool(matcher, constraints);
        if !trusted.is_empty() {
            return Ok(default_tagged(&matcher.deployments, &trusted));
        }
    }
    Err(TagRoutingError::NoDeployments {
        model: constraints.model.to_owned(),
        tags: render_tags(constraints.request_tags),
    })
}

// _trusted_only_pool: a constraint protected only when inherited policy carries the same value.
fn trusted_only_pool(matcher: &TagMatcher, constraints: &Constraints<'_>) -> Vec<usize> {
    let excluded = protected(
        constraints.inherited_excluded.as_ref(),
        constraints.excluded,
    );
    let required = protected(
        constraints.inherited_required.as_ref(),
        constraints.required,
    );
    let pool: Vec<usize> = (0..matcher.deployments.len()).collect();
    let allowed = exclude(&matcher.deployments, &pool, &excluded);
    require_all(&matcher.deployments, &allowed, &required)
}

fn protected(inherited: Option<&BTreeSet<String>>, caller: &BTreeSet<String>) -> BTreeSet<String> {
    match inherited {
        None => BTreeSet::new(),
        Some(values) => values.intersection(caller).cloned().collect(),
    }
}

// _resolve_constraint_only_pool: required tags narrow the healthy pool, otherwise default tags do, then fail-open runs.
pub fn resolve_constraint_only_pool(
    matcher: &TagMatcher,
    healthy: &[TagDeployment],
    constraints: &Constraints<'_>,
) -> Result<Vec<usize>, TagRoutingError> {
    let pool: Vec<usize> = (0..matcher.deployments.len()).collect();
    let selected = if constraints.required.is_empty() {
        let defaults = default_tagged(&matcher.deployments, &pool);
        exclude(&matcher.deployments, &defaults, constraints.excluded)
    } else {
        let allowed = exclude(&matcher.deployments, &pool, constraints.excluded);
        require_all(&matcher.deployments, &allowed, constraints.required)
    };
    resolve_or_fail_open(selected, matcher, healthy, constraints)
}

// _tag_known_to_group: a routing-confirmed tag counts as known even when no deployment carries it.
#[must_use]
pub fn tag_known_to_group(
    group: &[TagDeployment],
    positive: &[String],
    confirmed: &BTreeSet<String>,
) -> bool {
    let requested: BTreeSet<&String> = positive.iter().collect();
    if requested.iter().any(|tag| confirmed.contains(*tag)) {
        return true;
    }
    group
        .iter()
        .any(|deployment| requested.iter().any(|tag| deployment.tags.contains(*tag)))
}
