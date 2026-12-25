use std::sync::Mutex;

use super::{
    Accesses, Budgets, GROUP, Harness, Services, Step, fallback_errors, group, header, json, name,
    object, observed, observing, one_hop, parameterized, request, script, with_metadata,
};
use crate::fallback_attempts::metadata;
use crate::fallback_attempts::targets::{
    has_client_fallback_format, update_kwargs_before_fallbacks, validate_fallbacks,
};
use crate::fallback_observations::observer::FallbackOutcome;
use crate::fallback_plans::groups::get_pre_routing_selection;
use crate::model_catalog_lookup::alias::AliasMap;
use crate::router_predicates::JsonMap;
use betterlite_models::decisions::Json;
use serde_json::Number;

pub(super) async fn run() {
    answered_without_fallback().await;
    retry_then_fallback().await;
    latest_error_is_terminal().await;
    included_errors_header().await;
    denied_target_skipped().await;
    over_budget_target_skipped().await;
    provider_scoped_requests_stay_in_group().await;
    parameter_overrides_reach_the_hop().await;
    wrapper_bookkeeping().await;
    mock_fallback_switch().await;
    mock_fallback_lists_come_from_the_request().await;
    target_helpers();
}

async fn answered_without_fallback() {
    let harness = Harness::new(vec![group(GROUP, vec![name("backup")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::ok()]);
    let mut request = request(GROUP);
    let response = one_hop(&harness, &mut source, &mut request, &Services::default())
        .await
        .unwrap();
    assert_eq!(
        header(&response, "x-litellm-attempted-fallbacks"),
        Some(Json::Number(Number::from(0_i32)))
    );
    assert_eq!(
        header(&response, "x-litellm-attempted-retries"),
        Some(Json::Number(Number::from(0_i32)))
    );
    assert_eq!(header(&response, "x-litellm-max-retries"), None);
    assert_eq!(source.script.calls.len(), 1_usize);
    assert_eq!(source.script.calls[0].group, GROUP);
}

async fn retry_then_fallback() {
    let harness = Harness::new(vec![group(GROUP, vec![name("backup")])], 5_i64, 1_i64);
    let mut source = script(vec![
        Step::failed("first"),
        Step::failed("second"),
        Step::ok(),
    ]);
    let (seen, observers) = observing();
    let services = observed(&observers);
    let mut request = request(GROUP);
    request.insert(String::from("_target_order"), json("3"));
    let response = one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap();
    assert_eq!(source.script.calls.len(), 3_usize);
    assert_eq!(source.script.calls[2].group, "backup");
    assert_eq!(source.script.calls[0].target_order, Some(json("3")));
    assert!(source.script.calls[2].target_order.is_none());
    assert_eq!(source.script.calls[2].max_fallbacks, Some(5_i64));
    assert_eq!(source.script.calls[2].attempted_fallbacks, Some(1_i64));
    assert_eq!(
        source.script.calls[2].original_model_group.as_deref(),
        Some(GROUP)
    );
    assert_eq!(
        source.script.calls[2].metadata_model_group.as_deref(),
        Some("backup")
    );
    assert_eq!(source.script.calls[2].fallback_depth, Some(1_i64));
    assert_eq!(
        header(&response, "x-litellm-attempted-fallbacks"),
        Some(json("1"))
    );
    // the caller did not ask for include_fallback_errors, so the failures stay out of the response
    assert!(fallback_errors(&response).is_empty());
    assert_eq!(
        seen.seen.lock().unwrap().as_slice(),
        [(FallbackOutcome::Success, String::from(GROUP))]
    );
}

async fn latest_error_is_terminal() {
    let harness = Harness::new(vec![group(GROUP, vec![name("a"), name("b")])], 5_i64, 0_i64);
    let mut source = script(vec![
        Step::failed("group"),
        Step::failed("a"),
        Step::failed("b"),
    ]);
    let (seen, observers) = observing();
    let services = observed(&observers);
    let mut request = request(GROUP);
    let error = one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap_err();
    assert_eq!(error.class().metadata().status_code, 500_u16);
    assert!(error.to_string().contains('b'));
    assert_eq!(source.script.calls.len(), 3_usize);
    // every failed target reports the group and the exception its own level started with
    assert_eq!(
        seen.seen.lock().unwrap().as_slice(),
        [
            (FallbackOutcome::Failure, String::from("a")),
            (FallbackOutcome::Failure, String::from(GROUP)),
        ]
    );
    assert_eq!(seen.exceptions.lock().unwrap().as_slice(), ["a", "group"]);
}

async fn included_errors_header() {
    let harness = Harness::new(vec![group(GROUP, vec![name("a"), name("b")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::failed("group"), Step::failed("a"), Step::ok()]);
    let mut request = request(GROUP);
    request.insert(String::from("include_fallback_errors"), Json::Bool(true));
    let response = one_hop(&harness, &mut source, &mut request, &Services::default())
        .await
        .unwrap();
    assert_eq!(fallback_errors(&response).len(), 2_usize);
    // a's own walk reaches b, so the outer level stamps its own depth while both errors stay merged
    assert_eq!(
        header(&response, "x-litellm-attempted-fallbacks"),
        Some(Json::Number(Number::from(1_i32)))
    );
}

async fn denied_target_skipped() {
    let harness = Harness::new(
        vec![group(GROUP, vec![name("denied"), name("allowed")])],
        5_i64,
        0_i64,
    );
    let mut source = script(vec![Step::failed("group"), Step::ok()]);
    let access = Accesses {
        denied: vec![String::from("denied")],
        allowed: Mutex::new(Vec::new()),
    };
    let services = Services {
        access: Some(&access),
        budget: None,
        caller: None,
        observers: &[],
        cooldown: None,
    };
    let mut request = request(GROUP);
    let response = one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap();
    assert_eq!(
        header(&response, "x-litellm-attempted-fallbacks"),
        Some(Json::Number(Number::from(1_i32)))
    );
    assert_eq!(source.script.calls.len(), 2_usize);
    assert_eq!(source.script.calls[1].group, "allowed");
    assert_eq!(
        access.allowed.lock().unwrap().as_slice(),
        ["denied", "allowed"]
    );
}

async fn over_budget_target_skipped() {
    let harness = Harness::new(
        vec![group(GROUP, vec![name("over"), name("within")])],
        5_i64,
        0_i64,
    );
    let mut source = script(vec![Step::failed("group"), Step::ok()]);
    let budget = Budgets {
        over: vec![String::from("over")],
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
    one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap();
    assert_eq!(source.script.calls[1].group, "within");
    assert_eq!(
        budget.checked.lock().unwrap().as_slice(),
        ["over", "within"]
    );
}

// a request on a provider-scoped handler, or an upload, falls back only inside the group the caller named
async fn provider_scoped_requests_stay_in_group() {
    let cases = [
        ("_acreate_batch", Some(("batch_id", "batch-1"))),
        ("_acreate_file", None),
    ];
    for (original_function, resource) in cases {
        let harness = Harness::new(vec![group(GROUP, vec![name("other")])], 5_i64, 0_i64);
        let mut source = script(vec![Step::failed("group")]);
        let mut request = request(GROUP);
        request.insert(
            String::from("original_function"),
            Json::Text(String::from(original_function)),
        );
        if let Some((key, value)) = resource {
            request.insert(String::from(key), Json::Text(String::from(value)));
        }
        let error = one_hop(&harness, &mut source, &mut request, &Services::default())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("group"),
            "{original_function} lost the group error"
        );
        assert_eq!(
            source.script.calls.len(),
            1_usize,
            "{original_function} reached another group"
        );
    }
}

async fn parameter_overrides_reach_the_hop() {
    let harness = Harness::new(
        vec![group(
            GROUP,
            vec![
                parameterized("backup", &[("messages", json(r#""override""#))]),
                name("third"),
            ],
        )],
        5_i64,
        0_i64,
    );
    let mut source = script(vec![
        Step::failed("group"),
        Step::failed("backup"),
        Step::ok(),
    ]);
    let mut request = request(GROUP);
    one_hop(&harness, &mut source, &mut request, &Services::default())
        .await
        .unwrap();
    assert_eq!(source.script.calls[1].messages.as_deref(), Some("override"));
    assert_eq!(source.script.calls[2].messages.as_deref(), Some("override"));
    assert!(!request.contains_key("messages"));
}

async fn wrapper_bookkeeping() {
    let harness = Harness::new(vec![group(GROUP, vec![name("backup")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::failed("group"), Step::ok()]);
    let mut request = with_metadata(
        GROUP,
        &[(
            metadata::PRE_ROUTING_SELECTED_MODEL_KEY,
            json(r#""legacy-tier""#),
        )],
    );
    request.insert(
        String::from("litellm_metadata"),
        Json::Object(JsonMap::from([
            (String::from("attempted_fallbacks"), json("7")),
            (String::from("original_model_group"), json(r#""stale""#)),
        ])),
    );
    request.insert(String::from("disable_fallbacks"), Json::Bool(true));
    request.insert(String::from("mock_timeout"), Json::Bool(true));
    one_hop(&harness, &mut source, &mut request, &Services::default())
        .await
        .unwrap();
    let state = metadata::request_metadata(&request);
    assert_eq!(get_pre_routing_selection(&state), None);
    // get_metadata_variable_name_from_kwargs picks litellm_metadata whenever the request carries that key
    assert!(state.litellm_metadata.values.disable_fallbacks);
    assert_eq!(
        state.metadata.values.original_model_group.as_deref(),
        Some(GROUP)
    );
    assert_eq!(source.script.calls[0].attempted_fallbacks, Some(0_i64));
    // the deviation in docs/deviations/B310.yaml: the retry call has no mock_timeout input
    assert_eq!(source.script.calls[0].mock_timeout, Some(Json::Bool(true)));
    assert!(!request.contains_key("disable_fallbacks"));
    let sibling = object(&request, "litellm_metadata");
    assert!(!sibling.contains_key("attempted_fallbacks"));
    assert!(!sibling.contains_key("original_model_group"));
}

async fn mock_fallback_switch() {
    let harness = Harness::new(vec![group(GROUP, vec![name("backup")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::ok()]);
    let (seen, observers) = observing();
    let services = observed(&observers);
    let mut request = request(GROUP);
    request.insert(String::from("mock_testing_fallbacks"), Json::Bool(true));
    one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap();
    assert_eq!(source.script.calls.len(), 1_usize);
    assert_eq!(source.script.calls[0].group, "backup");
    // kwargs.get("fallbacks", self.fallbacks) prints the configured chain when the request carries none
    let exceptions = seen.exceptions.lock().unwrap();
    assert_eq!(exceptions.len(), 1_usize);
    assert!(
        exceptions[0].contains("[{'gpt-4o': ['backup']}]"),
        "{}",
        exceptions[0]
    );
}

async fn mock_fallback_lists_come_from_the_request() {
    let harness = Harness::new(vec![group(GROUP, vec![name("backup")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::ok()]);
    let (seen, observers) = observing();
    let services = observed(&observers);
    let mut request = request(GROUP);
    request.insert(String::from("mock_testing_fallbacks"), Json::Bool(true));
    request.insert(
        String::from("fallbacks"),
        json(r#"[{"legacy-tier": ["fallback-tier"]}]"#),
    );
    one_hop(&harness, &mut source, &mut request, &services)
        .await
        .unwrap();
    assert_eq!(source.script.calls.len(), 1_usize);
    assert_eq!(source.script.calls[0].group, "backup");
    let exceptions = seen.exceptions.lock().unwrap();
    assert_eq!(exceptions.len(), 1_usize);
    assert!(
        exceptions[0].contains("[{'legacy-tier': ['fallback-tier']}]"),
        "{}",
        exceptions[0]
    );
}

fn target_helpers() {
    validate_fallbacks(Some(&[json(r#"{"gpt-4o": ["backup"]}"#)])).unwrap();
    assert_eq!(
        validate_fallbacks(Some(&[json(r#""backup""#)]))
            .unwrap_err()
            .to_string(),
        "Item '\"backup\"' is not a dictionary."
    );
    assert_eq!(
        validate_fallbacks(Some(&[json(r#"{"a": [], "b": []}"#)]))
            .unwrap_err()
            .to_string(),
        "Dictionary '{\"a\":[],\"b\":[]}' must have exactly one key, but has 2 keys."
    );
    validate_fallbacks(None).unwrap();
    assert!(has_client_fallback_format(Some(&[
        json(r#""a""#),
        json(r#""b""#)
    ])));
    assert!(has_client_fallback_format(Some(&[json(
        r#"{"model": "a"}"#
    )])));
    assert!(!has_client_fallback_format(Some(&[json(
        r#"{"model": ["a"]}"#
    )])));
    assert!(!has_client_fallback_format(Some(&[
        json(r#"{"model": "a"}"#),
        json(r#""b""#)
    ])));
    assert!(!has_client_fallback_format(Some(&[])));
    assert!(!has_client_fallback_format(None));
    let mut request = JsonMap::from([(String::from("model"), Json::Text(String::from("gpt-4o")))]);
    update_kwargs_before_fallbacks(&mut request, GROUP, &AliasMap::new(), "metadata").unwrap();
    let state = metadata::request_metadata(&request);
    assert_eq!(state.metadata.values.model_group.as_deref(), Some(GROUP));
    assert_eq!(state.metadata.values.original_model_group, None);
    assert!(request.get("litellm_trace_id").is_some());
}
