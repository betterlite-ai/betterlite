use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_prompts::arguments::json::Object;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::tag_routing::deployment::TagDeployment;
use crate::tag_routing::error::{TagRoutingError, render_tags};
use crate::tag_routing::request::tags_from_request_kwargs;

use super::support::{
    Flags, deployment, fail_open, flagged, kwargs, policy, regexed, route, selected, strings,
};

const INHERITED_REQUIRED_ONLY: &str =
    r#"{"metadata": {"tags": ["ghost", "&beta"], "inherited_tags": ["&beta"]}}"#;
const INHERITED_EXCLUDED: &str =
    r#"{"metadata": {"tags": ["ghost", "!alpha"], "inherited_tags": ["!alpha"]}}"#;

pub(super) fn an_empty_healthy_pool_keeps_itself() {
    let healthy: Vec<TagDeployment> = Vec::new();
    let kwargs = kwargs(r#"{"enable_tag_filtering": true, "metadata": {"tags": ["alpha"]}}"#);
    let outcome = route(&policy(None, true, ""), None, &healthy, Some(&kwargs)).unwrap();
    assert!(selected(&healthy, &outcome).is_empty());
}

pub(super) fn missing_request_kwargs_keep_the_pool() {
    let deployments = vec![deployment("a", &["alpha"]), deployment("b", &["beta"])];
    let outcome = route(&policy(Some(true), true, ""), None, &deployments, None).unwrap();
    assert_eq!(selected(&deployments, &outcome), strings(&["a", "b"]));
}

pub(super) fn a_prefix_confirmation_blocks_the_unknown_rule() {
    let deployments = vec![
        flagged("a", &["alpha"], Flags::FAIL_OPEN),
        deployment("b", &["beta"]),
    ];
    let kwargs = kwargs(r#"{"metadata": {"tags": ["&alpha", "group:&ghost"]}}"#);
    let outcome = route(
        &policy(Some(true), true, "group:"),
        None,
        &deployments,
        Some(&kwargs),
    )
    .unwrap();
    assert_eq!(selected(&deployments, &outcome), strings(&["a", "b"]));
}

pub(super) fn an_unconfirmed_required_tag_hides_the_answer() {
    let deployments = vec![
        flagged("a", &["alpha"], Flags::FAIL_OPEN),
        deployment("b", &["beta"]),
    ];
    let kwargs = kwargs(r#"{"metadata": {"tags": ["&alpha", "&ghost"]}}"#);
    let error = route(
        &policy(Some(true), true, ""),
        None,
        &deployments,
        Some(&kwargs),
    )
    .unwrap_err();
    assert_eq!(
        error,
        TagRoutingError::NoDeployments {
            model: "group".to_owned(),
            tags: "['&alpha', '&ghost']".to_owned(),
        }
    );
}

pub(super) fn a_regex_deployment_without_a_user_agent_keeps_the_pool() {
    let regex_deployment = regexed("a", &[r"^User-Agent:\s*claude-code/"]);
    let deployments = [regex_deployment, deployment("b", &["beta"])];
    let kw = kwargs(r#"{"enable_tag_filtering": true, "metadata": {}}"#);
    let out = route(&policy(None, true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a", "b"]));
}

pub(super) fn inherited_tags_are_merged_once_in_order() {
    let deployments = vec![
        deployment("a", &["alpha"]),
        deployment("b", &["beta"]),
        deployment("c", &["gamma"]),
    ];
    let kwargs = kwargs(
        r#"{"metadata": {"tags": ["beta"], "inherited_tags": ["alpha", "beta", "beta"], "_consumed_request_tags": {"model_group": "group", "tags": ["beta"]}}}"#,
    );
    let outcome = route(
        &policy(Some(true), true, ""),
        None,
        &deployments,
        Some(&kwargs),
    )
    .unwrap();
    assert_eq!(selected(&deployments, &outcome), strings(&["a", "b"]));
    assert_eq!(
        outcome.diagnostic.unwrap().request_tags,
        strings(&["alpha", "beta"])
    );
}

pub(super) fn fail_open_keeps_only_the_inherited_required_carriers() {
    let mut deployments = fail_open(&[("a", &["alpha"])]);
    deployments.push(deployment("b", &["beta"]));
    let kw = kwargs(INHERITED_REQUIRED_ONLY);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["b"]));
}

pub(super) fn fail_open_keeps_the_pool_the_inherited_exclusion_allows() {
    let mut deployments = fail_open(&[("a", &["alpha"]), ("b", &["beta"])]);
    deployments.push(deployment("d", &["gamma"]));
    let kw = kwargs(INHERITED_EXCLUDED);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["b", "d"]));
}

pub(super) fn a_routing_prefix_is_stripped_from_inherited_tags() {
    let deployments = vec![
        flagged("a", &["alpha"], Flags::FAIL_OPEN),
        deployment("b", &["beta"]),
    ];
    let kw =
        kwargs(r#"{"metadata": {"tags": ["ghost", "&beta"], "inherited_tags": ["group:&beta"]}}"#);
    let out = route(
        &policy(Some(true), true, "group:"),
        None,
        &deployments,
        Some(&kw),
    )
    .unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["b"]));
}

pub(super) fn nested_litellm_params_are_the_tag_fallback() {
    let direct = object(r#"{"metadata": {"tags": ["a"]}}"#);
    assert_eq!(
        tags_from_request_kwargs(Some(&direct), None),
        strings(&["a"])
    );
    let nested = object(r#"{"litellm_params": {"metadata": {"tags": ["b"]}}}"#);
    assert_eq!(
        tags_from_request_kwargs(Some(&nested), None),
        strings(&["b"])
    );
    let both =
        object(r#"{"metadata": {"tags": ["a"]}, "litellm_params": {"metadata": {"tags": ["b"]}}}"#);
    assert_eq!(tags_from_request_kwargs(Some(&both), None), strings(&["a"]));
    let newer = object(r#"{"litellm_metadata": {"tags": ["c"]}, "metadata": {"tags": ["a"]}}"#);
    assert_eq!(
        tags_from_request_kwargs(Some(&newer), None),
        strings(&["c"])
    );
    let pinned = object(r#"{"metadata": {"tags": ["a"]}, "litellm_metadata": {"tags": ["c"]}}"#);
    assert_eq!(
        tags_from_request_kwargs(Some(&pinned), Some("metadata")),
        strings(&["a"])
    );
    assert_eq!(
        tags_from_request_kwargs(Some(&pinned), Some("")),
        strings(&["c"])
    );
    assert!(tags_from_request_kwargs(None, None).is_empty());
    let wrong_bucket = object(r#"{"metadata": "alpha"}"#);
    assert!(tags_from_request_kwargs(Some(&wrong_bucket), None).is_empty());
    let wrong_params = object(r#"{"litellm_params": "nested"}"#);
    assert!(tags_from_request_kwargs(Some(&wrong_params), None).is_empty());
}

pub(super) fn a_non_object_metadata_bucket_reads_as_untagged() {
    let deployments = vec![
        deployment("a", &["alpha"]),
        deployment("d", &["default"]),
        deployment("e", &["7"]),
    ];
    let kw = kwargs(r#"{"enable_tag_filtering": true, "metadata": "alpha"}"#);
    let outcome = route(&policy(None, true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &outcome), strings(&["d"]));
    let string_tags = kwargs(r#"{"enable_tag_filtering": true, "metadata": {"tags": "alpha"}}"#);
    let rounded = route(
        &policy(None, true, ""),
        None,
        &deployments,
        Some(&string_tags),
    )
    .unwrap();
    assert_eq!(selected(&deployments, &rounded), strings(&["d"]));
    let numeric = kwargs(r#"{"enable_tag_filtering": true, "metadata": {"tags": [7]}}"#);
    let numeric_outcome =
        route(&policy(None, true, ""), None, &deployments, Some(&numeric)).unwrap();
    assert_eq!(selected(&deployments, &numeric_outcome), strings(&["d"]));
}

pub(super) fn untagged_without_defaults_keeps_the_pool() {
    let deployments = [deployment("a", &["alpha"]), deployment("b", &["beta"])];
    let kw = kwargs(r#"{"enable_tag_filtering": true}"#);
    let out = route(&policy(None, true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a", "b"]));
}

pub(super) fn the_routing_request_tags_key_replaces_tags() {
    let deployments = vec![
        deployment("a", &["alpha"]),
        deployment("b", &["beta"]),
        deployment("c", &["beta"]),
    ];
    let kw = kwargs(r#"{"metadata": {"_routing_request_tags": ["beta"], "tags": ["alpha"]}}"#);
    let outcome = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &outcome), strings(&["b", "c"]));
    assert_eq!(outcome.diagnostic.unwrap().request_tags, strings(&["beta"]));
    let shaped = kwargs(r#"{"metadata": {"_routing_request_tags": "beta", "tags": ["alpha"]}}"#);
    let reshaped = route(
        &policy(Some(true), true, ""),
        None,
        &deployments,
        Some(&shaped),
    )
    .unwrap();
    assert_eq!(selected(&deployments, &reshaped), strings(&["a", "b", "c"]));
}

pub(super) fn the_first_group_override_wins() {
    let deployments = vec![
        flagged("a", &["alpha"], Flags::GROUP_DISABLE),
        flagged("b", &["beta"], Flags::GROUP_ENABLE),
    ];
    let kwargs = kwargs(r#"{"metadata": {"tags": ["beta"]}}"#);
    let outcome = route(&policy(None, true, ""), None, &deployments, Some(&kwargs)).unwrap();
    assert_eq!(selected(&deployments, &outcome), strings(&["a", "b"]));
    assert_eq!(outcome.diagnostic, None);
}

pub(super) fn a_consumed_stamp_error_renders_a_list() {
    let deployments = vec![deployment("a", &["alpha"]), deployment("b", &["beta"])];
    let kwargs = kwargs(
        r#"{"metadata": {"tags": ["alpha", "&ghost"], "_consumed_request_tags": {"model_group": "group", "tags": ["alpha"]}}}"#,
    );
    let error = route(
        &policy(Some(true), true, ""),
        None,
        &deployments,
        Some(&kwargs),
    )
    .unwrap_err();
    assert_eq!(
        error,
        TagRoutingError::NoDeployments {
            model: "group".to_owned(),
            tags: "['&ghost']".to_owned(),
        }
    );
}

pub(super) fn a_non_string_user_agent_builds_no_header() {
    let deployments = vec![
        regexed("a", &["^User-Agent: 7$"]),
        deployment("d", &["default"]),
    ];
    let kwargs = kwargs(r#"{"metadata": {"tags": ["pending"], "user_agent": 7}}"#);
    let outcome = route(
        &policy(Some(true), true, ""),
        None,
        &deployments,
        Some(&kwargs),
    )
    .unwrap();
    assert_eq!(selected(&deployments, &outcome), strings(&["d"]));
}

pub(super) fn a_required_tag_keeps_the_headers_out_of_the_positive_filter() {
    let deployments = vec![
        TagDeployment {
            tag_regex: strings(&["^User-Agent: claude-code/"]),
            ..deployment("a", &["alpha"])
        },
        deployment("b", &["alpha"]),
    ];
    let kw = kwargs(r#"{"metadata": {"tags": ["&alpha"], "user_agent": "claude-code/1.0"}}"#);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a", "b"]));
}

pub(super) fn render_tags_quotes_and_separates_like_python() {
    assert_eq!(
        render_tags(&strings(&["alpha", "&ghost"])),
        "['alpha', '&ghost']"
    );
    assert_eq!(render_tags(&strings(&[r"a\b"])), r"['a\\b']");
    assert_eq!(render_tags(&strings(&["c'd"])), r"['c\'d']");
    assert_eq!(render_tags(&[]), "[]");
}

pub(super) fn a_user_agent_without_regex_deployments_keeps_the_pool() {
    let deployments = [deployment("a", &["alpha"]), deployment("b", &["beta"])];
    let kw = kwargs(r#"{"metadata": {"user_agent": "claude-code/1.0"}}"#);
    let out = route(&policy(Some(true), true, ""), None, &deployments, Some(&kw)).unwrap();
    assert_eq!(selected(&deployments, &out), strings(&["a", "b"]));
}

pub(super) fn a_spec_projects_its_tags_and_flags() {
    let mut litellm_params = JsonObject::new();
    litellm_params.insert(
        "tags".to_owned(),
        Json::List(vec![Json::Text("alpha".to_owned())]),
    );
    litellm_params.insert(
        "tag_regex".to_owned(),
        Json::List(vec![Json::Text("^User-Agent".to_owned())]),
    );
    let mut model_info = JsonObject::new();
    model_info.insert("id".to_owned(), Json::Text("model-id".to_owned()));
    model_info.insert("enable_tag_filtering".to_owned(), Json::Bool(true));
    model_info.insert("allow_fail_open".to_owned(), Json::Bool(true));
    let spec = DeploymentSpec::new(
        "group".to_owned(),
        litellm_params,
        model_info,
        JsonObject::new(),
        || "generated".to_owned(),
    )
    .unwrap();
    let deployment = TagDeployment::from_spec(&spec);
    assert_eq!(deployment.id, "model-id");
    assert_eq!(deployment.tags, strings(&["alpha"]));
    assert!(!deployment.tag_regex.is_empty());
    assert_eq!(deployment.enable_tag_filtering, Some(true));
    assert!(deployment.allow_fail_open);
    let mut off_info = JsonObject::new();
    off_info.insert("enable_tag_filtering".to_owned(), Json::Bool(false));
    let off = DeploymentSpec::new(
        "group".to_owned(),
        JsonObject::new(),
        off_info,
        JsonObject::new(),
        || "generated".to_owned(),
    )
    .unwrap();
    let off_deployment = TagDeployment::from_spec(&off);
    assert_eq!(off_deployment.enable_tag_filtering, Some(false));
    assert!(!off_deployment.allow_fail_open);
}

fn object(text: &str) -> Object {
    serde_json::from_str(text).unwrap()
}
