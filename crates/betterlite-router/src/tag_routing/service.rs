use std::collections::BTreeSet;

use crate::tag_matchers::candidates::{
    DeploymentMatch, MatchVia, default_tagged, exclude, require_all,
};
use crate::tag_matchers::selection::TagMatcher;
use crate::tag_matchers::tokens::{split_tags, strip_routing_prefix};

use super::deployment::TagDeployment;
use super::error::TagRoutingError;
use super::request::{Metadata, RequestKwargs};
use super::resolve::{
    Constraints, resolve_constraint_only_pool, resolve_or_fail_open, tag_known_to_group,
};

// The router settings tag policy applies; the pinned declaration defaults leave filtering and the prefix unset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagPolicy {
    pub enable_tag_filtering: Option<bool>,
    pub match_any: bool,
    pub routing_prefix: String,
}

impl Default for TagPolicy {
    fn default() -> Self {
        Self {
            enable_tag_filtering: None,
            match_any: true,
            routing_prefix: String::new(),
        }
    }
}

// One request through tag policy: the group whose policy it reads and the healthy deployments it may pick.
pub struct TagRequest<'request> {
    pub model: &'request str,
    pub group: Option<&'request [TagDeployment]>,
    pub healthy: &'request [TagDeployment],
    pub kwargs: Option<&'request RequestKwargs>,
}

// The first match LiteLLM records in metadata["tag_routing"], without the caller's other metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagDiagnostic {
    pub matched_deployment: String,
    pub matched_via: MatchVia,
    pub matched_value: String,
    pub request_tags: Vec<String>,
    pub user_agent: String,
}

// The healthy pool tag policy keeps, and the diagnostic the call would record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagOutcome {
    pub selected: Vec<usize>,
    pub diagnostic: Option<TagDiagnostic>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagRouter {
    pub policy: TagPolicy,
}

// One request read into the pools and constraint sets get_deployments_for_tag computes once.
struct Selection<'request> {
    request: &'request TagRequest<'request>,
    metadata: &'request Metadata,
    group: &'request [TagDeployment],
    matcher: TagMatcher,
    pool: Vec<usize>,
    excluded: BTreeSet<String>,
    required: BTreeSet<String>,
    confirmed: BTreeSet<String>,
    inherited_required: Option<BTreeSet<String>>,
    inherited_excluded: Option<BTreeSet<String>>,
    headers: Vec<String>,
    positive: Vec<String>,
    candidates: Vec<usize>,
    has_positive_filter: bool,
    constraint_only: bool,
}

impl TagRouter {
    pub fn route(&self, request: &TagRequest<'_>) -> Result<TagOutcome, TagRoutingError> {
        if request.healthy.is_empty() {
            return Ok(unchanged(request));
        }
        let Some(kwargs) = request.kwargs else {
            return Ok(unchanged(request));
        };
        let group = group(request);
        if !self.enabled(kwargs, group) {
            return Ok(unchanged(request));
        }
        let Some(metadata) = kwargs.metadata.as_ref() else {
            return Ok(untagged(request));
        };
        self.filtered(request, metadata, group)
    }

    // get_deployments_for_tag: a request-level true always wins, and a request-level false never disables policy.
    fn enabled(&self, kwargs: &RequestKwargs, group: &[TagDeployment]) -> bool {
        if kwargs.enable_tag_filtering == Some(true) {
            return true;
        }
        let chain_override = group
            .iter()
            .find_map(|deployment| deployment.enable_tag_filtering);
        chain_override.or(self.policy.enable_tag_filtering) == Some(true)
    }

    fn filtered(
        &self,
        request: &TagRequest<'_>,
        metadata: &Metadata,
        group: &[TagDeployment],
    ) -> Result<TagOutcome, TagRoutingError> {
        let selection = Selection::new(request, metadata, group, &self.policy);
        let constraints = selection.constraints();
        if selection.constraint_only {
            let selected =
                resolve_constraint_only_pool(&selection.matcher, request.healthy, &constraints)?;
            return Ok(TagOutcome {
                selected,
                diagnostic: None,
            });
        }
        if !selection.has_positive_filter {
            return Ok(TagOutcome {
                selected: default_tagged(&selection.matcher.deployments, &selection.pool),
                diagnostic: None,
            });
        }
        selection.select_positive(self, &constraints)
    }
}

impl<'request> Selection<'request> {
    fn new(
        request: &'request TagRequest<'request>,
        metadata: &'request Metadata,
        group: &'request [TagDeployment],
        policy: &TagPolicy,
    ) -> Self {
        let matcher = matcher(request.healthy);
        let pool: Vec<usize> = (0..matcher.deployments.len()).collect();
        let (rewritten, confirmed) = strip_routing_prefix(&metadata.tags, &policy.routing_prefix);
        let parts = split_tags(&rewritten);
        let excluded: BTreeSet<String> = parts.excluded.into_iter().collect();
        let required: BTreeSet<String> = parts.required.into_iter().collect();
        let (inherited_required, inherited_excluded) =
            metadata.inherited_constraints(&policy.routing_prefix);
        let headers = metadata.header_strings();
        let allowed = exclude(&matcher.deployments, &pool, &excluded);
        let candidates = require_all(&matcher.deployments, &allowed, &required);
        let has_regex = candidates.iter().any(|index| {
            request
                .healthy
                .get(*index)
                .is_some_and(TagDeployment::has_tag_regex)
        });
        let has_positive_filter =
            !parts.positive.is_empty() || (!headers.is_empty() && has_regex && required.is_empty());
        let constraint_only =
            (!excluded.is_empty() || !required.is_empty()) && !has_positive_filter;
        Self {
            request,
            metadata,
            group,
            matcher,
            pool,
            excluded,
            required,
            confirmed,
            inherited_required,
            inherited_excluded,
            headers,
            positive: parts.positive,
            candidates,
            has_positive_filter,
            constraint_only,
        }
    }

    fn constraints(&self) -> Constraints<'_> {
        Constraints {
            excluded: &self.excluded,
            required: &self.required,
            inherited_excluded: self.inherited_excluded.clone(),
            inherited_required: self.inherited_required.clone(),
            confirmed: &self.confirmed,
            model: self.request.model,
            request_tags: &self.metadata.tags,
        }
    }

    // the positive path: matching candidates win, default-tagged candidates fill in, and a known tag with no healthy match fails open
    fn select_positive(
        &self,
        router: &TagRouter,
        constraints: &Constraints<'_>,
    ) -> Result<TagOutcome, TagRoutingError> {
        let found = self.matcher.match_pool(
            &self.candidates,
            &self.positive,
            &self.headers,
            router.policy.match_any,
        );
        let matched: Vec<usize> = found.matches.iter().map(|found| found.index).collect();
        let defaults: Vec<usize> = self
            .candidates
            .iter()
            .copied()
            .filter(|index| {
                self.request
                    .healthy
                    .get(*index)
                    .is_some_and(TagDeployment::is_default_tagged)
            })
            .collect();
        let diagnostic = self.diagnostic(&found.matches);
        if matched.is_empty() && defaults.is_empty() {
            return self.fail_open(constraints, diagnostic);
        }
        if matched.is_empty()
            && !self.positive.is_empty()
            && tag_known_to_group(self.group, &self.positive, &self.confirmed)
        {
            return self.fail_open(constraints, diagnostic);
        }
        let selected = if matched.is_empty() {
            defaults
        } else {
            matched
        };
        Ok(TagOutcome {
            selected,
            diagnostic,
        })
    }

    fn fail_open(
        &self,
        constraints: &Constraints<'_>,
        diagnostic: Option<TagDiagnostic>,
    ) -> Result<TagOutcome, TagRoutingError> {
        let selected =
            resolve_or_fail_open(Vec::new(), &self.matcher, self.request.healthy, constraints)?;
        Ok(TagOutcome {
            selected,
            diagnostic,
        })
    }

    fn diagnostic(&self, matches: &[DeploymentMatch]) -> Option<TagDiagnostic> {
        if self.metadata.has_tag_routing {
            return None;
        }
        let first = matches.first()?;
        let deployment = self.request.healthy.get(first.index)?;
        Some(TagDiagnostic {
            matched_deployment: deployment.model_name.clone(),
            matched_via: first.via,
            matched_value: first.value.clone(),
            request_tags: self.metadata.tags.clone(),
            user_agent: self.metadata.user_agent.clone(),
        })
    }
}

fn unchanged(request: &TagRequest<'_>) -> TagOutcome {
    TagOutcome {
        selected: (0..request.healthy.len()).collect(),
        diagnostic: None,
    }
}

// for Untagged requests use default deployments if set, else every healthy deployment
fn untagged(request: &TagRequest<'_>) -> TagOutcome {
    let matcher = matcher(request.healthy);
    let pool: Vec<usize> = (0..matcher.deployments.len()).collect();
    TagOutcome {
        selected: default_tagged(&matcher.deployments, &pool),
        diagnostic: None,
    }
}

// _all_deployments_or_fallback: the group the catalog answered, or the healthy pool when it answered none.
fn group<'request>(request: &TagRequest<'request>) -> &'request [TagDeployment] {
    request.group.unwrap_or(request.healthy)
}

fn matcher(healthy: &[TagDeployment]) -> TagMatcher {
    TagMatcher::new(healthy.iter().map(TagDeployment::tags).collect())
}
