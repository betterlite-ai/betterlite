use betterlite_prompts::arguments::json::Object;

use crate::tag_routing::deployment::TagDeployment;
use crate::tag_routing::error::TagRoutingError;
use crate::tag_routing::request::RequestKwargs;
use crate::tag_routing::service::{TagOutcome, TagPolicy, TagRequest, TagRouter};

pub(super) const MODEL: &str = "group";

#[derive(Clone, Copy)]
pub(super) struct Flags {
    pub(super) enable_tag_filtering: Option<bool>,
    pub(super) allow_fail_open: bool,
}

impl Flags {
    pub(super) const FAIL_OPEN: Self = Self {
        enable_tag_filtering: None,
        allow_fail_open: true,
    };

    pub(super) const GROUP_ENABLE: Self = Self {
        enable_tag_filtering: Some(true),
        allow_fail_open: false,
    };

    pub(super) const GROUP_DISABLE: Self = Self {
        enable_tag_filtering: Some(false),
        allow_fail_open: false,
    };
}

pub(super) fn deployment(id: &str, tags: &[&str]) -> TagDeployment {
    TagDeployment {
        id: id.to_owned(),
        model_name: MODEL.to_owned(),
        tags: strings(tags),
        tag_regex: Vec::new(),
        enable_tag_filtering: None,
        allow_fail_open: false,
    }
}

pub(super) fn flagged(id: &str, tags: &[&str], flags: Flags) -> TagDeployment {
    TagDeployment {
        enable_tag_filtering: flags.enable_tag_filtering,
        allow_fail_open: flags.allow_fail_open,
        ..deployment(id, tags)
    }
}

pub(super) fn regexed(id: &str, tag_regex: &[&str]) -> TagDeployment {
    TagDeployment {
        tag_regex: strings(tag_regex),
        ..deployment(id, &[])
    }
}

pub(super) fn deployments(rows: &[(&str, &[&str])]) -> Vec<TagDeployment> {
    let mut built = Vec::with_capacity(rows.len());
    for (id, tags) in rows {
        built.push(deployment(id, tags));
    }
    built
}

pub(super) fn fail_open(rows: &[(&str, &[&str])]) -> Vec<TagDeployment> {
    let mut built = Vec::with_capacity(rows.len());
    for (id, tags) in rows {
        built.push(flagged(id, tags, Flags::FAIL_OPEN));
    }
    built
}

pub(super) fn policy(
    enable_tag_filtering: Option<bool>,
    match_any: bool,
    prefix: &str,
) -> TagPolicy {
    TagPolicy {
        enable_tag_filtering,
        match_any,
        routing_prefix: prefix.to_owned(),
    }
}

// the kwargs a request carries, parsed exactly as the route boundary parses them
pub(super) fn kwargs(text: &str) -> RequestKwargs {
    let object: Object = serde_json::from_str(text).unwrap();
    RequestKwargs::from_object(&object, MODEL)
}

pub(super) fn route<'request>(
    policy: &TagPolicy,
    group: Option<&'request [TagDeployment]>,
    healthy: &'request [TagDeployment],
    kwargs: Option<&'request RequestKwargs>,
) -> Result<TagOutcome, TagRoutingError> {
    TagRouter {
        policy: policy.clone(),
    }
    .route(&TagRequest {
        model: MODEL,
        group,
        healthy,
        kwargs,
    })
}

pub(super) fn selected(healthy: &[TagDeployment], outcome: &TagOutcome) -> Vec<String> {
    outcome
        .selected
        .iter()
        .filter_map(|index| healthy.get(*index))
        .map(|deployment| deployment.id.clone())
        .collect()
}

pub(super) fn assert_tag_error(result: Result<TagOutcome, TagRoutingError>) {
    let error = result.unwrap_err();
    assert!(error.to_string().contains("tags configuration"));
}

pub(super) fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_owned()).collect()
}
