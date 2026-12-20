use crate::tag_matchers::candidates::MatchVia;
use crate::tag_routing::service::TagPolicy;

use super::support::{
    Flags, assert_tag_error, deployment, deployments, fail_open, flagged, kwargs, policy, regexed,
    route, selected, strings,
};

const CONSUMED: &str = r#"{"metadata": {"tags": ["alpha", "beta"], "_consumed_request_tags": {"model_group": "group", "tags": ["alpha"]}}}"#;
const OTHER_STAMP: &str = r#"{"metadata": {"tags": ["alpha", "beta"], "_consumed_request_tags": {"model_group": "other", "tags": ["alpha"]}}}"#;

pub(super) fn request_true_enables() {
    let deployments = deployments(&[("a", &["alpha"]), ("b", &["beta"]), ("c", &[])]);
    let kw = kwargs(r#"{"enable_tag_filtering": true, "metadata": {"tags": ["alpha"]}}"#);
    let out = route(&policy(None, true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a"]));
}

pub(super) fn request_false_cannot_disable() {
    let mut deployments = deployments(&[("a", &["alpha"])]);
    deployments.push(flagged("b", &["beta"], Flags::GROUP_ENABLE));
    let kw = kwargs(r#"{"enable_tag_filtering": false, "metadata": {"tags": ["alpha"]}}"#);
    let out = route(&policy(None, true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a"]));
}

pub(super) fn group_override_enables() {
    let mut deployments = deployments(&[("a", &["alpha"])]);
    deployments.push(flagged("b", &["beta"], Flags::GROUP_ENABLE));
    let kw = kwargs(r#"{"metadata": {"tags": ["beta"]}}"#);
    let out = route(&policy(None, true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["b"]));
}

pub(super) fn router_default_enables() {
    let deployments = [deployment("a", &["alpha"]), deployment("b", &["beta"])];
    let kw = kwargs(r#"{"metadata": {"tags": ["alpha"]}}"#);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a"]));
}

pub(super) fn disabled_filtering_keeps_the_pool() {
    let deployments = [deployment("a", &["alpha"]), deployment("b", &["beta"])];
    let kw = kwargs(r#"{"metadata": {"tags": ["alpha"]}}"#);
    let out = route(&policy(None, true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a", "b"]));
}

pub(super) fn no_metadata_bucket_uses_default_tags() {
    let deployments = [deployment("a", &["default"]), deployment("b", &["alpha"])];
    let kw = kwargs(r#"{"enable_tag_filtering": true}"#);
    let out = route(&policy(None, true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a"]));
}

pub(super) fn empty_metadata_bucket_uses_default_tags() {
    let deployments = [deployment("a", &["alpha"]), deployment("b", &["default"])];
    let kw = kwargs(r#"{"enable_tag_filtering": true, "metadata": {}}"#);
    let out = route(&policy(None, true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["b"]));
}

pub(super) fn match_any_false_requires_every_tag() {
    let mut deployments = deployments(&[("a", &["alpha"]), ("b", &["alpha", "beta"])]);
    deployments.push(deployment("c", &["beta"]));
    let kw = kwargs(r#"{"metadata": {"tags": ["alpha", "beta"]}}"#);
    let out = route(
        &policy(Some(true), false, ""),
        None,
        &deployments,
        Some(&kw),
    )
    .unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["b"]));
}

pub(super) fn excluded_tags_drop_from_the_default_pool() {
    let deployments = deployments(&[("a", &["alpha"]), ("b", &["beta"]), ("c", &[])]);
    let kw = kwargs(r#"{"metadata": {"tags": ["!alpha"]}}"#);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["b", "c"]));
}

pub(super) fn required_tags_keep_only_their_carriers() {
    let mut deployments = deployments(&[("a", &["alpha"]), ("b", &["alpha", "beta"])]);
    deployments.push(deployment("c", &["beta"]));
    let kw = kwargs(r#"{"metadata": {"tags": ["&alpha"]}}"#);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a", "b"]));
}

pub(super) fn default_tags_fill_a_positive_filter_with_no_match() {
    let deployments = [deployment("a", &["alpha"]), deployment("d", &["default"])];
    let kw = kwargs(r#"{"metadata": {"tags": ["gamma"]}}"#);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["d"]));
}

pub(super) fn diagnostic_records_the_first_match() {
    let deployments = vec![deployment("a", &["alpha"]), deployment("b", &["alpha"])];
    let kwargs = kwargs(r#"{"metadata": {"tags": ["alpha"], "user_agent": "claude-code/1.0"}}"#);
    let outcome = route(
        &policy(Some(true), true, ""),
        None,
        &deployments,
        Some(&kwargs),
    )
    .unwrap();
    let diagnostic = outcome.diagnostic.unwrap();
    assert_eq!(diagnostic.matched_deployment, "group");
    assert_eq!(diagnostic.matched_via, MatchVia::Tags);
    assert_eq!(diagnostic.matched_value, "alpha");
    assert_eq!(diagnostic.request_tags, strings(&["alpha"]));
    assert_eq!(diagnostic.user_agent, "claude-code/1.0");
}

pub(super) fn an_existing_diagnostic_stays() {
    let deployments = [deployment("a", &["alpha"])];
    let kw = kwargs(r#"{"metadata": {"tags": ["alpha"], "tag_routing": {"kept": true}}}"#);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a"]));
    assert_eq!(out.diagnostic, None);
}

pub(super) fn user_agent_regex_selects_a_deployment() {
    let regex_deployment = regexed("a", &[r"^User-Agent:\s*claude-code/"]);
    let deployments = [regex_deployment, deployment("b", &["beta"])];
    let kw = kwargs(r#"{"metadata": {"user_agent": "claude-code/1.0"}}"#);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a"]));
}

pub(super) fn consumed_tags_leave_the_request() {
    let mut deployments = deployments(&[("a", &["alpha"]), ("b", &["beta"])]);
    deployments.push(deployment("c", &["alpha", "beta"]));
    let kw = kwargs(CONSUMED);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["b", "c"]));
}

pub(super) fn a_stamp_for_another_group_keeps_the_tags() {
    let deployments = [deployment("a", &["alpha"]), deployment("b", &["beta"])];
    let kw = kwargs(OTHER_STAMP);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a", "b"]));
}

pub(super) fn inherited_required_tags_stay_protected() {
    let deployments = vec![flagged("a", &["alpha"], Flags::FAIL_OPEN)];
    let kwargs = kwargs(r#"{"metadata": {"tags": ["&ghost"], "inherited_tags": ["&ghost"]}}"#);
    let error = route(
        &policy(Some(true), true, ""),
        None,
        &deployments,
        Some(&kwargs),
    )
    .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Not allowed to access model due to tags configuration. Passed model=group and tags=['&ghost']"
    );
}

pub(super) fn no_inherited_provenance_discards_the_constraint() {
    let deployments = vec![flagged("a", &["alpha"], Flags::FAIL_OPEN)];
    let kwargs = kwargs(r#"{"metadata": {"tags": ["&ghost"]}}"#);
    let outcome = route(
        &policy(Some(true), true, ""),
        None,
        &deployments,
        Some(&kwargs),
    )
    .unwrap();
    assert_eq!(selected(&deployments, &outcome), strings(&["a"]));
}

pub(super) fn an_unknown_required_tag_blocks_fail_open() {
    let mut deployments = fail_open(&[("a", &["alpha"])]);
    deployments.push(deployment("b", &["beta"]));
    let kw = kwargs(r#"{"metadata": {"tags": ["&alpha", "&ghost"]}}"#);
    assert_tag_error(route(
        &policy(Some(true), true, ""),
        None,
        &deployments,
        Some(&kw),
    ));
}

pub(super) fn a_known_positive_tag_without_a_healthy_match_fails_closed() {
    let group = vec![
        deployment("a", &["alpha"]),
        deployment("b", &["beta"]),
        deployment("c", &["default"]),
    ];
    let healthy = vec![deployment("b", &["beta"]), deployment("c", &["default"])];
    let kwargs = kwargs(r#"{"enable_tag_filtering": true, "metadata": {"tags": ["alpha"]}}"#);
    let error = route(
        &policy(None, true, ""),
        Some(&group),
        &healthy,
        Some(&kwargs),
    )
    .unwrap_err();
    assert!(error.to_string().contains("tags configuration"));
}

pub(super) fn an_unknown_positive_tag_takes_the_defaults() {
    let group = vec![
        deployment("a", &["alpha"]),
        deployment("b", &["beta"]),
        deployment("c", &["default"]),
    ];
    let healthy = vec![deployment("b", &["beta"]), deployment("c", &["default"])];
    let kwargs = kwargs(r#"{"enable_tag_filtering": true, "metadata": {"tags": ["zeta"]}}"#);
    let outcome = route(
        &policy(None, true, ""),
        Some(&group),
        &healthy,
        Some(&kwargs),
    )
    .unwrap();
    assert_eq!(selected(&healthy, &outcome), strings(&["c"]));
}

pub(super) fn a_group_false_overrides_the_router_default() {
    let mut deployments = deployments(&[("a", &["alpha"])]);
    deployments.push(flagged("b", &["beta"], Flags::GROUP_DISABLE));
    let kw = kwargs(r#"{"metadata": {"tags": ["alpha"]}}"#);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a", "b"]));
}

pub(super) fn a_request_true_beats_a_group_false() {
    let mut deployments = deployments(&[("a", &["alpha"])]);
    deployments.push(flagged("b", &["beta"], Flags::GROUP_DISABLE));
    let kw = kwargs(r#"{"enable_tag_filtering": true, "metadata": {"tags": ["alpha"]}}"#);
    let out = route(&policy(None, true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a"]));
}

pub(super) fn fail_open_returns_the_trusted_default_pool() {
    let deployments = [flagged("a", &["beta"], Flags::FAIL_OPEN)];
    let kw = kwargs(r#"{"metadata": {"tags": ["!beta"]}}"#);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a"]));
}

pub(super) fn a_positive_tag_with_no_defaults_fails_open_when_allowed() {
    let deployments = [flagged("a", &["alpha"], Flags::FAIL_OPEN)];
    let kw = kwargs(r#"{"metadata": {"tags": ["zeta"]}}"#);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a"]));
}

pub(super) fn fail_open_absent_raises_the_tag_error() {
    let deployments = [deployment("a", &["beta"])];
    let kw = kwargs(r#"{"metadata": {"tags": ["!beta"]}}"#);
    assert_tag_error(route(
        &policy(Some(true), true, ""),
        None,
        &deployments,
        Some(&kw),
    ));
}

pub(super) fn the_pinned_policy_defaults_leave_filtering_off() {
    let defaults = TagPolicy::default();
    assert_eq!(defaults.enable_tag_filtering, None);
    assert!(defaults.match_any && defaults.routing_prefix.is_empty());
}
