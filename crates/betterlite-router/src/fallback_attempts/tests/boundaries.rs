use std::sync::Mutex;

use super::{
    Accesses, Budgets, GROUP, Harness, Services, Step, group, groups, json, name, object, one_hop,
    parameterized, request, script, with_metadata,
};
use crate::fallback_attempts::error::FallbackError;
use crate::fallback_attempts::hops::request_integer;
use crate::fallback_attempts::metadata;
use crate::fallback_attempts::targets::{
    references_provider_resource, stamp_hop_metadata, update_kwargs_before_fallbacks,
    validate_fallbacks,
};
use crate::fallback_plans::groups::record_disable_fallbacks;
use crate::model_catalog_lookup::alias::{AliasMap, AliasTarget};
use crate::router_predicates::JsonMap;
use betterlite_models::decisions::Json;
use serde_json::Number;

pub(super) async fn run() {
    depth_bound_stops_before_any_target().await;
    one_more_depth_reaches_the_target().await;
    parameter_overrides_do_not_carry_to_a_later_sibling().await;
    request_bounds_override_the_configured_ones().await;
    attempted_target_skipped_across_levels().await;
    repeated_target_is_checked_before_it_is_skipped().await;
    repeat_of_failed_group_never_reaches_the_checks().await;
    parameterized_retarget_of_the_failed_group_is_attempted().await;
    provider_scoped_retarget_of_its_group_is_attempted().await;
    provider_scoped_predicates();
    metadata_keys();
    request_metadata_boundaries();
    stale_disable_fallbacks_is_cleared_when_not_disabled();
    fallback_validation_boundaries();
    alias_stamp_boundaries();
    plain_model_alias_boundaries();
    kwargs_reject_a_non_object_bucket();
    hop_stamp_keeps_the_parent_stamp();
    hop_stamp_rejects_a_non_object_bucket();
}

async fn depth_bound_stops_before_any_target() {
    let harness = Harness::new(vec![group(GROUP, vec![name("a")])], 0_i64, 0_i64);
    let mut source = script(vec![Step::failed("group")]);
    let mut request = request(GROUP);
    let error = one_hop(&harness, &mut source, &mut request, &Services::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("group"));
    assert_eq!(source.script.calls.len(), 1_usize);
}

async fn one_more_depth_reaches_the_target() {
    let harness = Harness::new(vec![group(GROUP, vec![name("a")])], 1_i64, 0_i64);
    let mut source = script(vec![Step::failed("group"), Step::failed("target")]);
    let mut request = request(GROUP);
    let error = one_hop(&harness, &mut source, &mut request, &Services::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("target"));
    assert_eq!(source.script.calls.len(), 2_usize);
    assert_eq!(source.script.calls[1].fallback_depth, Some(1_i64));
}

// a nested walk stopped by max_fallbacks leaves the later sibling the failed hop's request, not the earlier target's entries
async fn parameter_overrides_do_not_carry_to_a_later_sibling() {
    let harness = Harness::new(
        vec![group(
            GROUP,
            vec![
                parameterized("a", &[("messages", json(r#""override""#))]),
                name("b"),
            ],
        )],
        1_i64,
        0_i64,
    );
    let mut source = script(vec![
        Step::failed("group"),
        Step::failed("target"),
        Step::ok(),
    ]);
    let mut request = request(GROUP);
    one_hop(&harness, &mut source, &mut request, &Services::default())
        .await
        .unwrap();
    assert_eq!(groups(&source), [GROUP, "a", "b"]);
    assert_eq!(source.script.calls[1].messages.as_deref(), Some("override"));
    // the deviation in docs/deviations/B310.yaml: LiteLLM's one kwargs dict carries the entry into the sibling
    assert!(source.script.calls[2].messages.is_none());
    assert_eq!(source.script.calls[2].fallback_depth, Some(2_i64));
    assert!(!request.contains_key("messages"));
}

// a request may carry fallback_depth and max_fallbacks, and both bound the walk before the configured depth
async fn request_bounds_override_the_configured_ones() {
    for (key, value) in [("max_fallbacks", 0_i64), ("fallback_depth", 5_i64)] {
        let harness = Harness::new(vec![group(GROUP, vec![name("a")])], 5_i64, 0_i64);
        let mut source = script(vec![Step::failed("group")]);
        let mut request = request(GROUP);
        request.insert(String::from(key), Json::Number(Number::from(value)));
        let error = one_hop(&harness, &mut source, &mut request, &Services::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("group"));
        assert_eq!(source.script.calls.len(), 1_usize);
    }
}

async fn attempted_target_skipped_across_levels() {
    let harness = Harness::new(vec![group("*", vec![name("a"), name("b")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::failed("group"), Step::failed("a"), Step::ok()]);
    let mut request = request(GROUP);
    one_hop(&harness, &mut source, &mut request, &Services::default())
        .await
        .unwrap();
    assert_eq!(groups(&source), [GROUP, "a", "b"]);
    assert_eq!(source.script.calls[2].fallback_depth, Some(2_i64));
}

// the access and budget checks run again before an already-attempted target is skipped
async fn repeated_target_is_checked_before_it_is_skipped() {
    let harness = Harness::new(
        vec![group("*", vec![name("a"), name("b"), name("c")])],
        5_i64,
        0_i64,
    );
    let mut source = script(vec![
        Step::failed("group"),
        Step::failed("a"),
        Step::failed("b"),
        Step::ok(),
    ]);
    let access = Accesses::default();
    let budget = Budgets::default();
    let services = Services {
        access: Some(&access),
        budget: Some(&budget),
        caller: None,
        observers: &[],
        cooldown: None,
    };
    let mut request = request(GROUP);
    one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap();
    assert_eq!(groups(&source), [GROUP, "a", "b", "c"]);
    assert_eq!(source.script.calls[3].fallback_depth, Some(3_i64));
    assert_eq!(
        access.allowed.lock().unwrap().as_slice(),
        ["a", "b", "a", "c"]
    );
    assert_eq!(
        budget.checked.lock().unwrap().as_slice(),
        ["a", "b", "a", "c"]
    );
}

async fn repeat_of_failed_group_never_reaches_the_checks() {
    let harness = Harness::new(
        vec![group(GROUP, vec![name(GROUP), name("b")])],
        5_i64,
        0_i64,
    );
    let mut source = script(vec![Step::failed("group"), Step::ok()]);
    let access = Accesses::default();
    let budget = Budgets::default();
    let services = Services {
        access: Some(&access),
        budget: Some(&budget),
        caller: None,
        observers: &[],
        cooldown: None,
    };
    let mut request = request(GROUP);
    one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap();
    assert_eq!(source.script.calls[1].group, "b");
    assert_eq!(access.allowed.lock().unwrap().as_slice(), ["b"]);
    assert_eq!(budget.checked.lock().unwrap().as_slice(), ["b"]);
}

// a configured dict entry re-targets the failed group with its own parameters, so it is not the same target
async fn parameterized_retarget_of_the_failed_group_is_attempted() {
    let harness = Harness::new(
        vec![group(
            GROUP,
            vec![
                parameterized(GROUP, &[("order", Json::Number(Number::from(1_i32)))]),
                name("b"),
            ],
        )],
        5_i64,
        0_i64,
    );
    let mut source = script(vec![
        Step::failed("group"),
        Step::failed("retarget"),
        Step::ok(),
    ]);
    let access = Accesses::default();
    let services = Services {
        access: Some(&access),
        budget: None,
        caller: None,
        observers: &[],
        cooldown: None,
    };
    let mut request = request(GROUP);
    one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap();
    assert_eq!(groups(&source), [GROUP, GROUP, "b"]);
    // a re-target of the failed group needs no access check, so only the new target is checked
    assert_eq!(access.allowed.lock().unwrap().as_slice(), ["b"]);
}

// a provider-scoped request may re-target its own group with other parameters, and that retarget skips the budget recheck
async fn provider_scoped_retarget_of_its_group_is_attempted() {
    let harness = Harness::new(
        vec![group(
            GROUP,
            vec![
                parameterized(GROUP, &[("order", Json::Number(Number::from(1_i32)))]),
                name("other"),
            ],
        )],
        5_i64,
        0_i64,
    );
    let mut source = script(vec![Step::failed("group"), Step::failed("retarget")]);
    let budget = Budgets {
        over: vec![String::from(GROUP)],
        checked: Mutex::new(Vec::new()),
    };
    let services = Services {
        access: None,
        budget: Some(&budget),
        caller: None,
        observers: &[],
        cooldown: None,
    };
    let mut request = request(GROUP);
    request.insert(
        String::from("original_function"),
        Json::Text(String::from("_acreate_batch")),
    );
    request.insert(
        String::from("batch_id"),
        Json::Text(String::from("batch-1")),
    );
    let error = one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("retarget"));
    assert_eq!(source.script.calls.len(), 2_usize);
    assert_eq!(source.script.calls[1].group, GROUP);
    assert!(budget.checked.lock().unwrap().is_empty());
}

fn provider_scoped_predicates() {
    let batch = Some("_acreate_batch");
    assert!(!references_provider_resource(
        None,
        None,
        &field("batch_id", Json::Text(String::from("b")))
    ));
    assert!(!references_provider_resource(
        batch,
        None,
        &field("batch_id", Json::Null)
    ));
    assert!(!references_provider_resource(batch, None, &JsonMap::new()));
    assert!(references_provider_resource(
        batch,
        None,
        &field("batch_id", Json::Text(String::new()))
    ));
    assert!(references_provider_resource(
        batch,
        None,
        &field("input_file_id", Json::Number(Number::from(0_i32)))
    ));
    assert!(references_provider_resource(
        None,
        Some("afile_delete"),
        &field("file_id", Json::Text(String::from("f")))
    ));
    // an ordinary handler leaves a request that happens to carry an id free to fall back across groups
    assert!(!references_provider_resource(
        Some("acompletion"),
        None,
        &field("batch_id", Json::Text(String::from("b")))
    ));
}

fn field(key: &str, value: Json) -> JsonMap {
    JsonMap::from([(key.to_owned(), value)])
}

fn metadata_keys() {
    assert_eq!(metadata::router_metadata_key(None), "metadata");
    assert_eq!(metadata::router_metadata_key(Some("")), "metadata");
    assert_eq!(
        metadata::router_metadata_key(Some("batch")),
        "litellm_metadata"
    );
    assert_eq!(
        metadata::router_metadata_key(Some("_ageneric_api_call_with_fallbacks")),
        "litellm_metadata"
    );
    assert_eq!(
        metadata::router_metadata_key(Some("acompletion")),
        "metadata"
    );
    assert_eq!(
        metadata::sibling_metadata_key("metadata"),
        "litellm_metadata"
    );
    assert_eq!(
        metadata::sibling_metadata_key("litellm_metadata"),
        "metadata"
    );
}

fn request_metadata_boundaries() {
    let mut request = JsonMap::from([
        (String::from("model"), Json::Number(Number::from(7_i32))),
        (String::from("num_retries"), Json::Text(String::from("two"))),
        (String::from("include_fallback_errors"), Json::Bool(true)),
    ]);
    assert_eq!(
        metadata::model_group(&request).unwrap_err().to_string(),
        "the request field model must be a string"
    );
    assert_eq!(
        request_integer(&request, "num_retries")
            .unwrap_err()
            .to_string(),
        "the request field num_retries must be an integer"
    );
    assert!(metadata::include_fallback_errors(&request));
    request.insert(
        String::from("include_fallback_errors"),
        Json::Text(String::from("true")),
    );
    assert!(!metadata::include_fallback_errors(&request));
    assert_eq!(request_integer(&request, "missing").unwrap(), None);
    request.insert(String::from("max_fallbacks"), Json::Null);
    assert_eq!(request_integer(&request, "max_fallbacks").unwrap(), None);
}

// a hop that did not disable fallbacks drops whatever _disable_fallbacks the request carried
fn stale_disable_fallbacks_is_cleared_when_not_disabled() {
    for stale in [Json::Bool(true), Json::Bool(false), Json::Null] {
        let mut request = JsonMap::from([(
            String::from("metadata"),
            Json::Object(JsonMap::from([(String::from("_disable_fallbacks"), stale)])),
        )]);
        let mut state = metadata::request_metadata(&request);
        record_disable_fallbacks(&mut state, false);
        metadata::write_metadata_state(&mut request, &state);
        assert_eq!(
            request.get("metadata"),
            Some(&Json::Object(JsonMap::new())),
            "a stale _disable_fallbacks must be removed"
        );
    }
}

fn fallback_validation_boundaries() {
    validate_fallbacks(Some(&[json(r#"{"gpt-4o": ["a"]}"#)])).unwrap();
}

fn alias_stamp_boundaries() {
    let mut request = JsonMap::from([
        (
            String::from("model"),
            Json::Text(String::from("gpt-4o-alias")),
        ),
        (
            String::from("litellm_trace_id"),
            Json::Text(String::from("kept")),
        ),
        (
            String::from("metadata"),
            Json::Object(JsonMap::from([(
                String::from("model_group"),
                Json::Text(String::from("old")),
            )])),
        ),
    ]);
    let mut aliases = AliasMap::new();
    aliases.insert(
        String::from("gpt-4o-alias"),
        AliasTarget::Name(String::from("gpt-4o")),
    );
    update_kwargs_before_fallbacks(&mut request, "gpt-4o-alias", &aliases, "metadata").unwrap();
    let state = metadata::request_metadata(&request);
    let values = &state.metadata.values;
    assert_eq!(values.model_group.as_deref(), Some("gpt-4o-alias"));
    assert_eq!(request.get("litellm_trace_id"), Some(&json(r#""kept""#)));
    let bucket = object(&request, "metadata");
    let stamped = bucket.get("model_group_alias");
    assert_eq!(stamped, Some(&json(r#""gpt-4o-alias""#)));
}

fn plain_model_alias_boundaries() {
    let mut aliases = AliasMap::new();
    aliases.insert(
        String::from("gpt-4o-alias"),
        AliasTarget::Name(String::from("gpt-4o")),
    );
    let mut request = JsonMap::new();
    update_kwargs_before_fallbacks(&mut request, "gpt-4o", &aliases, "metadata").unwrap();
    let bucket = object(&request, "metadata");
    assert_eq!(bucket.get("model_group_alias"), Some(&Json::Null));
    assert!(request.get("litellm_trace_id").is_some());
}

fn kwargs_reject_a_non_object_bucket() {
    let mut broken = JsonMap::from([(
        String::from("metadata"),
        Json::Text(String::from("not an object")),
    )]);
    let aliases = AliasMap::new();
    let error =
        update_kwargs_before_fallbacks(&mut broken, "gpt-4o", &aliases, "metadata").unwrap_err();
    assert!(matches!(error, FallbackError::InvalidField { .. }));
    assert_eq!(
        error.to_string(),
        "the request field metadata must be an object"
    );
}

fn hop_stamp_keeps_the_parent_stamp() {
    let mut request = with_metadata(
        "next",
        &[
            ("original_model_group", json(r#""root""#)),
            ("model_group", json(r#""stale""#)),
            ("attempted_fallbacks", json("9")),
            ("pre_routing_selected_model", json(r#""tier""#)),
        ],
    );
    stamp_hop_metadata(&mut request, "metadata", "parent", 2_i64).unwrap();
    let bucket = object(&request, "metadata");
    assert_eq!(bucket.get("original_model_group"), Some(&json(r#""root""#)));
    assert_eq!(bucket.get("model_group"), Some(&json(r#""next""#)));
    assert_eq!(bucket.get("attempted_fallbacks"), Some(&json("2")));
    assert_eq!(
        bucket.get("pre_routing_selected_model"),
        Some(&json(r#""tier""#))
    );
}

fn hop_stamp_rejects_a_non_object_bucket() {
    let mut broken = JsonMap::from([(String::from("metadata"), Json::List(Vec::new()))]);
    let error = stamp_hop_metadata(&mut broken, "metadata", "parent", 1_i64).unwrap_err();
    assert_eq!(
        error.to_string(),
        "the request field metadata must be an object"
    );
}
