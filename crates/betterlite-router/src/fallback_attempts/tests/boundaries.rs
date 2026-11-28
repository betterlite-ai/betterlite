use std::sync::Mutex;

use super::{
    Accesses, Budgets, Driver, GROUP, Harness, Services, Step, ZeroDraws, drive, group, name,
    parameterized, request, resolver, script,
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
    request_bounds_override_the_configured_ones().await;
    attempted_target_skipped_across_levels().await;
    repeated_target_is_checked_before_it_is_skipped().await;
    repeat_of_failed_group_never_reaches_the_checks().await;
    parameterized_retarget_of_the_failed_group_is_attempted().await;
    provider_scoped_retarget_of_its_group_is_attempted().await;
    provider_scoped_predicates();
    metadata_boundaries();
    stale_disable_fallbacks_is_cleared_when_not_disabled();
    target_boundaries();
}

async fn depth_bound_stops_before_any_target() {
    let harness = Harness::new(vec![group(GROUP, vec![name("a")])], 0_i64, 0_i64);
    let mut source = script(vec![Step::failed("group")]);
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let mut request = request(GROUP);
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    let error = drive(&harness, &mut driver, &mut request, &Services::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("group"));
    assert_eq!(source.script.calls.len(), 1_usize);
}

async fn one_more_depth_reaches_the_target() {
    let harness = Harness::new(vec![group(GROUP, vec![name("a")])], 1_i64, 0_i64);
    let mut source = script(vec![Step::failed("group"), Step::failed("target")]);
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let mut request = request(GROUP);
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    let error = drive(&harness, &mut driver, &mut request, &Services::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("target"));
    assert_eq!(source.script.calls.len(), 2_usize);
    assert_eq!(source.script.calls[1].fallback_depth, Some(1_i64));
}

// a request may carry fallback_depth and max_fallbacks, and both bound the walk before the configured depth
async fn request_bounds_override_the_configured_ones() {
    for (key, value) in [("max_fallbacks", 0_i64), ("fallback_depth", 5_i64)] {
        let harness = Harness::new(vec![group(GROUP, vec![name("a")])], 5_i64, 0_i64);
        let mut source = script(vec![Step::failed("group")]);
        let mut ordinary = resolver(harness.settings.fallbacks.clone());
        let mut random = ZeroDraws { draws: 0 };
        let mut request = request(GROUP);
        request.insert(String::from(key), Json::Number(Number::from(value)));
        let mut driver = Driver {
            source: &mut source,
            resolver: &mut ordinary,
            random: &mut random,
        };
        let error = drive(&harness, &mut driver, &mut request, &Services::default())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("group"));
        assert_eq!(source.script.calls.len(), 1_usize);
    }
}

async fn attempted_target_skipped_across_levels() {
    let harness = Harness::new(vec![group("*", vec![name("a"), name("b")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::failed("group"), Step::failed("a"), Step::ok()]);
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let mut request = request(GROUP);
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    drive(&harness, &mut driver, &mut request, &Services::default())
        .await
        .unwrap();
    let groups: Vec<&str> = source
        .script
        .calls
        .iter()
        .map(|call| call.group.as_str())
        .collect();
    assert_eq!(groups, [GROUP, "a", "b"]);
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
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let access = Accesses::default();
    let budget = Budgets::default();
    let services = Services {
        access: Some(&access),
        budget: Some(&budget),
        observers: &[],
    };
    let mut request = request(GROUP);
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    drive(&harness, &mut driver, &mut request, &services)
        .await
        .unwrap();
    let groups: Vec<&str> = source
        .script
        .calls
        .iter()
        .map(|call| call.group.as_str())
        .collect();
    assert_eq!(groups, [GROUP, "a", "b", "c"]);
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
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let access = Accesses::default();
    let budget = Budgets::default();
    let services = Services {
        access: Some(&access),
        budget: Some(&budget),
        observers: &[],
    };
    let mut request = request(GROUP);
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    drive(&harness, &mut driver, &mut request, &services)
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
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let access = Accesses::default();
    let services = Services {
        access: Some(&access),
        budget: None,
        observers: &[],
    };
    let mut request = request(GROUP);
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    drive(&harness, &mut driver, &mut request, &services)
        .await
        .unwrap();
    let groups: Vec<&str> = source
        .script
        .calls
        .iter()
        .map(|call| call.group.as_str())
        .collect();
    assert_eq!(groups, [GROUP, GROUP, "b"]);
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
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let budget = Budgets {
        over: vec![String::from(GROUP)],
        checked: Mutex::new(Vec::new()),
    };
    let services = Services {
        access: None,
        budget: Some(&budget),
        observers: &[],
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
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    let error = drive(&harness, &mut driver, &mut request, &services)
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

fn metadata_boundaries() {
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
            Json::Object(indexmap::IndexMap::from([(
                String::from("_disable_fallbacks"),
                stale,
            )])),
        )]);
        let mut state = metadata::request_metadata(&request);
        record_disable_fallbacks(&mut state, false);
        metadata::write_metadata_state(&mut request, &state);
        assert_eq!(
            request.get("metadata"),
            Some(&Json::Object(indexmap::IndexMap::new())),
            "a stale _disable_fallbacks must be removed"
        );
    }
}

fn target_boundaries() {
    assert!(
        validate_fallbacks(Some(&[Json::Object(indexmap::IndexMap::from([(
            String::from("gpt-4o"),
            Json::List(vec![Json::Text(String::from("a"))]),
        )]))]))
        .is_ok()
    );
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
            Json::Object(indexmap::IndexMap::from([(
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
    assert_eq!(
        state.metadata.values.model_group.as_deref(),
        Some("gpt-4o-alias")
    );
    assert_eq!(
        request.get("litellm_trace_id"),
        Some(&Json::Text(String::from("kept")))
    );
    let object = match request.get("metadata") {
        Some(Json::Object(fields)) => fields.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            indexmap::IndexMap::new()
        }
    };
    assert_eq!(
        object.get("model_group_alias"),
        Some(&Json::Text(String::from("gpt-4o-alias")))
    );
    let mut plain = JsonMap::new();
    update_kwargs_before_fallbacks(&mut plain, "gpt-4o", &aliases, "metadata").unwrap();
    let bucket = match plain.get("metadata") {
        Some(Json::Object(fields)) => fields.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            indexmap::IndexMap::new()
        }
    };
    assert_eq!(bucket.get("model_group_alias"), Some(&Json::Null));
    assert!(plain.get("litellm_trace_id").is_some());
    let mut broken = JsonMap::from([(
        String::from("metadata"),
        Json::Text(String::from("not an object")),
    )]);
    let error =
        update_kwargs_before_fallbacks(&mut broken, "gpt-4o", &aliases, "metadata").unwrap_err();
    assert!(matches!(error, FallbackError::InvalidField { .. }));
    assert_eq!(
        error.to_string(),
        "the request field metadata must be an object"
    );
    hop_stamp_boundaries();
}

fn hop_stamp_boundaries() {
    let mut request = JsonMap::from([
        (String::from("model"), Json::Text(String::from("next"))),
        (
            String::from("metadata"),
            Json::Object(indexmap::IndexMap::from([
                (
                    String::from("original_model_group"),
                    Json::Text(String::from("root")),
                ),
                (
                    String::from("model_group"),
                    Json::Text(String::from("stale")),
                ),
                (
                    String::from("attempted_fallbacks"),
                    Json::Number(Number::from(9_i32)),
                ),
                (
                    String::from("pre_routing_selected_model"),
                    Json::Text(String::from("tier")),
                ),
            ])),
        ),
    ]);
    stamp_hop_metadata(&mut request, "metadata", "parent", 2_i64).unwrap();
    let object = match request.get("metadata") {
        Some(Json::Object(fields)) => fields.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            indexmap::IndexMap::new()
        }
    };
    assert_eq!(
        object.get("original_model_group"),
        Some(&Json::Text(String::from("root")))
    );
    assert_eq!(
        object.get("model_group"),
        Some(&Json::Text(String::from("next")))
    );
    assert_eq!(
        object.get("attempted_fallbacks"),
        Some(&Json::Number(Number::from(2_i32)))
    );
    assert_eq!(
        object.get("pre_routing_selected_model"),
        Some(&Json::Text(String::from("tier")))
    );
    let mut broken = JsonMap::from([(String::from("metadata"), Json::List(Vec::new()))]);
    let error = stamp_hop_metadata(&mut broken, "metadata", "parent", 1_i64).unwrap_err();
    assert_eq!(
        error.to_string(),
        "the request field metadata must be an object"
    );
}
