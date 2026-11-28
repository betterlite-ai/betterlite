use std::sync::Mutex;

use super::{
    Accesses, Budgets, Driver, Events, GROUP, Harness, Services, Step, ZeroDraws, drive,
    fallback_errors, group, header, j, name, parameterized, request, resolver, script,
    with_metadata,
};
use crate::fallback_attempts::metadata;
use crate::fallback_attempts::targets::{
    has_client_fallback_format, update_kwargs_before_fallbacks, validate_fallbacks,
};
use crate::fallback_observations::observer::FallbackOutcome;
use crate::fallback_plans::groups::get_pre_routing_selection;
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
    provider_resource_stays_in_group().await;
    provider_creation_stays_in_group().await;
    parameter_overrides_reach_the_hop().await;
    wrapper_bookkeeping().await;
    mock_fallback_switch().await;
    mock_fallback_lists_come_from_the_request().await;
    target_helpers();
}

async fn answered_without_fallback() {
    let harness = Harness::new(vec![group(GROUP, vec![name("backup")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::ok()]);
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let mut request = request(GROUP);
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    let response = drive(&harness, &mut driver, &mut request, &Services::default())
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
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let seen = std::sync::Arc::new(Events::default());
    let observers: Vec<
        std::sync::Arc<dyn crate::fallback_observations::observer::FallbackObserver>,
    > = vec![seen.clone()];
    let services = Services {
        access: None,
        budget: None,
        observers: &observers,
    };
    let mut request = request(GROUP);
    request.insert(
        String::from("_target_order"),
        Json::Number(Number::from(3_i32)),
    );
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    let response = drive(&harness, &mut driver, &mut request, &services)
        .await
        .unwrap();
    assert_eq!(source.script.calls.len(), 3_usize);
    assert_eq!(source.script.calls[2].group, "backup");
    assert_eq!(
        source.script.calls[0].target_order,
        Some(Json::Number(Number::from(3_i32)))
    );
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
        Some(Json::Number(Number::from(1_i32)))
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
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let seen = std::sync::Arc::new(Events::default());
    let observers: Vec<
        std::sync::Arc<dyn crate::fallback_observations::observer::FallbackObserver>,
    > = vec![seen.clone()];
    let services = Services {
        access: None,
        budget: None,
        observers: &observers,
    };
    let mut request = request(GROUP);
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    let error = drive(&harness, &mut driver, &mut request, &services)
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
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let mut request = request(GROUP);
    request.insert(String::from("include_fallback_errors"), Json::Bool(true));
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    let response = drive(&harness, &mut driver, &mut request, &Services::default())
        .await
        .unwrap();
    assert_eq!(fallback_errors(&response).len(), 2_usize);
    assert_eq!(
        header(&response, "x-litellm-attempted-fallbacks"),
        Some(Json::Number(Number::from(2_i32)))
    );
}

async fn denied_target_skipped() {
    let harness = Harness::new(
        vec![group(GROUP, vec![name("denied"), name("allowed")])],
        5_i64,
        0_i64,
    );
    let mut source = script(vec![Step::failed("group"), Step::ok()]);
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let access = Accesses {
        denied: vec![String::from("denied")],
        allowed: Mutex::new(Vec::new()),
    };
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
    let response = drive(&harness, &mut driver, &mut request, &services)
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
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let budget = Budgets {
        over: vec![String::from("over")],
        checked: Mutex::new(Vec::new()),
    };
    let services = Services {
        access: None,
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
    assert_eq!(source.script.calls[1].group, "within");
    assert_eq!(
        budget.checked.lock().unwrap().as_slice(),
        ["over", "within"]
    );
}

async fn provider_resource_stays_in_group() {
    let harness = Harness::new(vec![group(GROUP, vec![name("other")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::failed("group")]);
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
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
    let error = drive(&harness, &mut driver, &mut request, &Services::default())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("group"));
    assert_eq!(source.script.calls.len(), 1_usize);
}

// a file upload creates a provider resource, so its own fallback walk stays inside the named group
async fn provider_creation_stays_in_group() {
    let harness = Harness::new(vec![group(GROUP, vec![name("other")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::failed("group")]);
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let mut request = request(GROUP);
    request.insert(
        String::from("original_function"),
        Json::Text(String::from("_acreate_file")),
    );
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

async fn parameter_overrides_reach_the_hop() {
    let harness = Harness::new(
        vec![group(
            GROUP,
            vec![
                parameterized("backup", &[("messages", j(r#""override""#))]),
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
    assert_eq!(source.script.calls[1].messages.as_deref(), Some("override"));
    assert_eq!(source.script.calls[2].messages.as_deref(), Some("override"));
    assert!(!request.contains_key("messages"));
}

async fn wrapper_bookkeeping() {
    let harness = Harness::new(vec![group(GROUP, vec![name("backup")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::failed("group"), Step::ok()]);
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let mut request = with_metadata(
        GROUP,
        &[(
            metadata::PRE_ROUTING_SELECTED_MODEL_KEY,
            Json::Text(String::from("legacy-tier")),
        )],
    );
    request.insert(
        String::from("litellm_metadata"),
        Json::Object(JsonMap::from([
            (
                String::from("attempted_fallbacks"),
                Json::Number(Number::from(7_i32)),
            ),
            (
                String::from("original_model_group"),
                Json::Text(String::from("stale")),
            ),
        ])),
    );
    request.insert(String::from("disable_fallbacks"), Json::Bool(true));
    request.insert(String::from("mock_timeout"), Json::Bool(true));
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    drive(&harness, &mut driver, &mut request, &Services::default())
        .await
        .unwrap();
    let state = metadata::request_metadata(&request);
    assert_eq!(get_pre_routing_selection(&state), None);
    assert!(state.metadata.values.disable_fallbacks);
    assert_eq!(
        state.metadata.values.original_model_group.as_deref(),
        Some(GROUP)
    );
    assert_eq!(source.script.calls[0].attempted_fallbacks, Some(0_i64));
    // the deviation in docs/deviations/B310.yaml: the retry call has no mock_timeout input
    assert_eq!(source.script.calls[0].mock_timeout, Some(Json::Bool(true)));
    assert!(!request.contains_key("disable_fallbacks"));
    let sibling = match request.get("litellm_metadata") {
        Some(Json::Object(fields)) => fields.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::List(_)) => {
            JsonMap::new()
        }
    };
    assert!(!sibling.contains_key("attempted_fallbacks"));
    assert!(!sibling.contains_key("original_model_group"));
}

async fn mock_fallback_switch() {
    let harness = Harness::new(vec![group(GROUP, vec![name("backup")])], 5_i64, 0_i64);
    let mut source = script(vec![Step::ok()]);
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let seen = std::sync::Arc::new(Events::default());
    let observers: Vec<
        std::sync::Arc<dyn crate::fallback_observations::observer::FallbackObserver>,
    > = vec![seen.clone()];
    let services = Services {
        access: None,
        budget: None,
        observers: &observers,
    };
    let mut request = request(GROUP);
    request.insert(String::from("mock_testing_fallbacks"), Json::Bool(true));
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    drive(&harness, &mut driver, &mut request, &services)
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
    let mut ordinary = resolver(harness.settings.fallbacks.clone());
    let mut random = ZeroDraws { draws: 0 };
    let seen = std::sync::Arc::new(Events::default());
    let observers: Vec<
        std::sync::Arc<dyn crate::fallback_observations::observer::FallbackObserver>,
    > = vec![seen.clone()];
    let services = Services {
        access: None,
        budget: None,
        observers: &observers,
    };
    let mut request = request(GROUP);
    request.insert(String::from("mock_testing_fallbacks"), Json::Bool(true));
    request.insert(
        String::from("fallbacks"),
        j(r#"[{"legacy-tier": ["fallback-tier"]}]"#),
    );
    let mut driver = Driver {
        source: &mut source,
        resolver: &mut ordinary,
        random: &mut random,
    };
    drive(&harness, &mut driver, &mut request, &services)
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
    assert!(validate_fallbacks(Some(&[j(r#"{"gpt-4o": ["backup"]}"#)])).is_ok());
    assert_eq!(
        validate_fallbacks(Some(&[j(r#""backup""#)]))
            .unwrap_err()
            .to_string(),
        "Item '\"backup\"' is not a dictionary."
    );
    assert_eq!(
        validate_fallbacks(Some(&[j(r#"{"a": [], "b": []}"#)]))
            .unwrap_err()
            .to_string(),
        "Dictionary '{\"a\":[],\"b\":[]}' must have exactly one key, but has 2 keys."
    );
    assert!(validate_fallbacks(None).is_ok());
    assert!(has_client_fallback_format(Some(&[
        j(r#""a""#),
        j(r#""b""#)
    ])));
    assert!(has_client_fallback_format(Some(&[j(r#"{"model": "a"}"#)])));
    assert!(!has_client_fallback_format(Some(&[j(
        r#"{"model": ["a"]}"#
    )])));
    assert!(!has_client_fallback_format(Some(&[
        j(r#"{"model": "a"}"#),
        j(r#""b""#)
    ])));
    assert!(!has_client_fallback_format(Some(&[])));
    assert!(!has_client_fallback_format(None));
    let mut request = JsonMap::from([(String::from("model"), Json::Text(String::from("gpt-4o")))]);
    update_kwargs_before_fallbacks(
        &mut request,
        GROUP,
        &crate::model_catalog_lookup::alias::AliasMap::new(),
        "metadata",
    )
    .unwrap();
    let state = metadata::request_metadata(&request);
    assert_eq!(state.metadata.values.model_group.as_deref(), Some(GROUP));
    assert_eq!(state.metadata.values.original_model_group, None);
    assert!(request.get("litellm_trace_id").is_some());
}
