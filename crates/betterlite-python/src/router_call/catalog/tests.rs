#![cfg(test)]

use std::{pin::pin, sync::Arc, time::Duration};

use betterlite_models::decisions::Json;
use betterlite_models::model_catalog_keys::ModelCostKeys;
use betterlite_models::model_registration::{
    CostMapFetcher as _, JsonObject, ModelInfoLookup as _,
};
use betterlite_openai::compatible_models::TokenLimits;
use betterlite_router::deployment_model_info::types::DiscoveredDeploymentModelInfo;
use betterlite_router::strategy_dispatch::args::{SelectorArgs, UsageArgs};
use betterlite_router::strategy_dispatch::strategy::RoutingStrategy as Strategy;
use betterlite_router_ports::proxy_router::construction::NoFetchError;
use betterlite_router_ports::proxy_router::model_info::RouterModelInfoLookup as _;
use futures_util::FutureExt as _;
use pyo3::exceptions::PyNotImplementedError;
use pyo3::types::PyAnyMethods as _;
use pyo3::{Bound, Python};
use pyo3_async_runtimes::tokio::get_runtime;
use rstest::rstest;
use serde_json::Number;

use super::request::{Selection, count};
use super::selection::Picker;
use super::{NativeRouterCatalog, build, checked, decode};
use crate::completion::error::NativeError;
mod catalog_admission;
mod catalog_indexes;
mod catalog_weights;
mod support;
use self::support::{
    Cooling, LimitDetails, admission_timeout, configured, fixture, initial_settings,
    latency_rejection, parse, rate_limit_message, read_settings, router, select_async, values,
};

const INITIAL: &str = r#"{"model_list":[{"model_name":"red","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"a","access_groups":["staff"]}}],"timeout":45,"num_retries":4}"#;
const ROW: &str = r#"{"model_name":"blue","litellm_params":{"model":"openai/gpt-4o-mini"},"model_info":{"id":"b","access_groups":["staff","all"]},"tag":"pool"}"#;

#[test]
fn catalog_reads() {
    Python::initialize();
    Python::attach(|py| {
        let catalog = fixture(py);
        assert_eq!(catalog.model_names("null").unwrap(), r#"["red"]"#);
        assert_eq!(catalog.model_ids(r#""red""#, "false").unwrap(), r#"["a"]"#);
        assert_eq!(catalog.has_model_id(r#""a""#).unwrap(), "true");
        let row = catalog.deployment(r#""a""#).unwrap();
        assert_eq!(row, catalog.model_info(r#""a""#).unwrap());
        assert_eq!(
            catalog.model_list("null", "null").unwrap(),
            format!("[{row}]")
        );
        assert_eq!(catalog.deployment(r#""x""#).unwrap(), "null");
        assert_eq!(catalog.model_info(r#""x""#).unwrap(), "null");
        let group = values(&catalog.model_group_info(r#""red""#).unwrap());
        assert_eq!(group.get("providers"), Some(&parse(r#"["openai"]"#)));
        assert_eq!(catalog.model_group_info(r#""x""#).unwrap(), "null");
        assert_eq!(
            catalog.model_access_groups("null", "null", "null").unwrap(),
            r#"{"staff":["red"]}"#
        );
    });
}

#[test]
fn catalog_edits() {
    Python::initialize();
    Python::attach(|py| {
        let handle = router(py);
        let class = py.get_type::<NativeRouterCatalog>();
        let catalog = class
            .call1((&handle,))
            .unwrap()
            .cast_into::<NativeRouterCatalog>()
            .unwrap();
        let other = class
            .call1((&handle,))
            .unwrap()
            .cast_into::<NativeRouterCatalog>()
            .unwrap();
        let added = catalog.borrow_mut().add_deployment(ROW).unwrap();
        assert_eq!(values(&added).get("tag"), Some(&parse(r#""pool""#)));
        assert_eq!(other.borrow().deployment(r#""b""#).unwrap(), added);
        assert_eq!(catalog.borrow_mut().add_deployment(ROW).unwrap(), "null");
        assert_eq!(catalog.borrow_mut().upsert_deployment(ROW).unwrap(), "null");
        let changed = catalog
            .borrow_mut()
            .upsert_deployment(&ROW.replace("blue", "new"))
            .unwrap();
        assert_eq!(
            other.borrow().model_names("null").unwrap(),
            r#"["red","new"]"#
        );
        assert_eq!(
            catalog.borrow_mut().delete_deployment(r#""b""#).unwrap(),
            changed
        );
        assert_eq!(
            catalog.borrow_mut().delete_deployment(r#""b""#).unwrap(),
            "null"
        );
    });
}

#[test]
fn catalog_replace() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let reply = catalog.set_model_list(&format!("[{ROW}]")).unwrap();
        assert_eq!(reply, "null");
        assert_eq!(catalog.model_names("null").unwrap(), r#"["blue"]"#);
        assert_eq!(catalog.has_model_id(r#""a""#).unwrap(), "false");
        let access = catalog
            .model_access_groups("null", r#""all""#, "null")
            .unwrap();
        assert_eq!(access, r#"{"all":["blue"]}"#);
        let request = r#"{"model":"blue","input":"hello"}"#;
        let selected = values(&catalog.available_deployment(py, request).unwrap());
        assert_eq!(selected.get("model_name"), Some(&parse(r#""blue""#)));
    });
}

#[rstest]
#[case::global(r#"{"litellm_allowed_fails":11}"#, 11)]
#[case::explicit(r#"{"litellm_allowed_fails":11,"allowed_fails":2}"#, 2)]
#[case::zero(r#"{"allowed_fails":0}"#, 0)]
fn catalog_startup_global(#[case] overrides: &str, #[case] expected: u32) {
    let mut config = values(INITIAL);
    config.extend(values(overrides));
    let limit = Json::Number(Number::from(expected));
    Python::initialize();
    Python::attach(|py| {
        let owner = configured(py, &serde_json::to_string(&config).unwrap());
        let mut opened = build(&owner.borrow(), "{}").unwrap();
        let settings = values(&opened.get_settings().unwrap());
        assert_eq!(settings.get("allowed_fails"), Some(&limit));
        assert_eq!(settings.get("context_window_fallbacks"), Some(&parse("[]")));
        opened.update_settings(r#"[["timeout",17]]"#).unwrap();
        let router = owner.borrow().endpoints.source.current().unwrap();
        assert_eq!(router.applied_settings().allowed_fails, Some(expected));
    });
}

#[test]
fn catalog_shared_settings() {
    Python::initialize();
    Python::attach(|py| {
        let config = INITIAL.replace(
            r#""timeout":45"#,
            r#""timeout":45,"fallbacks":[{"*":["red"]}],"retry_policy":{"DefaultRetries":2}"#,
        );
        let handle = configured(py, &config);
        let class = py.get_type::<NativeRouterCatalog>();
        let first = class.call1((&handle,)).unwrap();
        let initial = initial_settings(&first);
        let other = class.call1((&handle, r#"{"num_retries":8}"#)).unwrap();
        assert_eq!(read_settings(&other), initial);
        let changes = r#"[["num_retries",9],["routing_strategy","lar1"],["model_group_alias",{"nick":"red"}]]"#;
        first.call_method1("update_settings", (changes,)).unwrap();
        assert_eq!(read_settings(&other).get("num_retries"), Some(&parse("9")));
        drop(first);
        drop(other);
        let reopened = class.call1((&handle,)).unwrap();
        let args = (r#"[["timeout",17]]"#,);
        reopened.call_method1("update_settings", args).unwrap();
        let result = read_settings(&reopened);
        assert_eq!(result.get("retry_policy"), initial.get("retry_policy"));
        assert_eq!(result.get("timeout"), Some(&parse("17")));
        assert_eq!(result.get("num_retries"), Some(&parse("9")));
        assert_eq!(result.get("routing_strategy"), Some(&parse(r#""lar1""#)));
        assert_eq!(
            result.get("model_group_alias"),
            Some(&parse(r#"{"nick":"red"}"#))
        );
        let same = handle.borrow().endpoints.source.current().unwrap();
        assert_eq!(same.applied_settings().num_retries, Some(9));
        let request = r#"{"model":"nick","request_kwargs":{"routing_strategy":"simple-shuffle"}}"#;
        let error = reopened
            .call_method1("available_deployment", (request,))
            .unwrap_err();
        assert!(error.is_instance_of::<PyNotImplementedError>(py));
    });
}

#[test]
fn catalog_reader_lifetime() {
    Python::initialize();
    Python::attach(|py| {
        let handle = router(py);
        let class = py.get_type::<NativeRouterCatalog>();
        let reader = handle.borrow();
        let catalog = class.call1((&handle,)).unwrap();
        drop(reader);
        let weak = py
            .import("weakref")
            .unwrap()
            .call_method1("ref", (&catalog,))
            .unwrap();
        drop(catalog);
        assert!(!weak.call0().unwrap().is_none());
        drop(handle);
        assert!(weak.call0().unwrap().is_none());
    });
}

#[test]
fn catalog_settings() {
    Python::initialize();
    Python::attach(|py| {
        let overrides =
            r#"{"timeout":12.5,"cooldown_time":9.5,"context_window_fallbacks":[{"blue":["red"]}]}"#;
        let mut config = values(INITIAL);
        config.extend(values(overrides));
        let handle = configured(py, &serde_json::to_string(&config).unwrap());
        let mut catalog = build(&handle.borrow(), "{}").unwrap();
        support::assert_catalog_startup(&values(&catalog.get_settings().unwrap()));
        let pairs = r#"[["num_retries","3"],["timeout",30.5],["retry_policy",{"DefaultRetries":1}],["optional_pre_call_checks",["prompt_caching"]]]"#;
        assert_eq!(catalog.update_settings(pairs).unwrap(), "null");
        let settings = values(&catalog.get_settings().unwrap());
        assert_eq!(settings.get("num_retries"), Some(&parse("3")));
        assert_eq!(settings.get("timeout"), Some(&parse("30")));
        let shared = handle.borrow().endpoints.source.current().unwrap();
        let applied = shared.applied_settings();
        assert_eq!(applied.num_retries, Some(3));
        assert_eq!(applied.retry_policy.as_ref().unwrap().fallback, Some(1));
        assert_eq!(applied.optional_pre_call_checks.as_ref().unwrap().len(), 1);
    });
}

#[rstest]
#[case::bad_id("deployment", "4")]
#[case::bad_json("model_names", "{")]
#[case::bad_row("add_deployment", r#"{"model_name":"broken"}"#)]
#[case::bad_list("set_model_list", "{}")]
#[case::bad_model("available_deployment", r#"{"model":true}"#)]
#[case::bad_update("update_settings", "{}")]
#[case::bad_count("update_settings", r#"[["num_retries","bad"]]"#)]
#[case::bad_policy("update_settings", r#"[["retry_policy",{"DefaultRetries":"bad"}]]"#)]
fn catalog_bad_input(#[case] method: &str, #[case] input: &str) {
    Python::initialize();
    let payload = Python::attach(|py| {
        let catalog = Bound::new(py, fixture(py)).unwrap();
        let error = catalog.call_method1(method, (input,)).unwrap_err();
        support::native_failure(py, &error)
    });
    assert_eq!(payload.get("type"), Some(&parse(r#""ValueError""#)));
}

#[test]
fn catalog_aliases_and_groups() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let edits = r#"[["model_group_alias",{"nick":"red","secret":{"model":"red","hidden":true}}],["routing_groups",[{"group_name":"pool","models":["red"],"routing_strategy":"simple-shuffle"}]]]"#;
        catalog.update_settings(edits).unwrap();
        assert_eq!(
            catalog.model_names("null").unwrap(),
            r#"["nick","pool","red"]"#
        );
        let settings = values(&catalog.get_settings().unwrap());
        assert_eq!(
            settings.get("routing_groups"),
            Some(&parse(
                r#"[{"group_name":"pool","models":["red"],"routing_strategy":"simple-shuffle","routing_strategy_args":null}]"#
            ))
        );
        let red = catalog.deployment(r#""a""#).unwrap();
        let grouped = catalog
            .available_deployment(py, r#"{"model":"pool"}"#)
            .unwrap();
        let aliased = catalog
            .available_deployment(py, r#"{"model":"nick"}"#)
            .unwrap();
        assert_eq!(grouped, red);
        assert_eq!(aliased, red);
        catalog
            .update_settings(r#"[["routing_groups",null],["model_group_alias",{}]]"#)
            .unwrap();
        assert_eq!(catalog.model_names("null").unwrap(), r#"["red"]"#);
        let error = catalog
            .available_deployment(py, r#"{"model":"pool"}"#)
            .unwrap_err();
        assert!(error.is_instance_of::<NativeError>(py));
        let ordered = r#"[["model_group_alias",[["zeta","red"],["alpha",{"model":"red","hidden":false}]]],["tag_routing_prefix","os.environ/BLUE:"]]"#;
        catalog.update_settings(ordered).unwrap();
        let names = catalog.model_names("null").unwrap();
        assert_eq!(names, r#"["zeta","alpha","red"]"#);
        let applied = catalog.target.data.live.router.applied_settings();
        let prefix = applied.tag_routing_prefix.as_deref();
        assert_eq!(prefix, Some("os.environ/BLUE:"));
        let clear = r#"[["tag_routing_prefix",null],["model_group_alias",[["alpha","red"],["zeta","red"]]]]"#;
        catalog.update_settings(clear).unwrap();
        let reset = catalog.target.data.live.router.applied_settings();
        assert_eq!(reset.tag_routing_prefix.as_deref(), Some(""));
        let reordered = catalog.model_names("null").unwrap();
        assert_eq!(reordered, r#"["alpha","zeta","red"]"#);
    });
}

#[test]
fn catalog_selectors() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let initial = r#"[["routing_strategy_args",{"ttl":42}]]"#;
        catalog.update_settings(initial).unwrap();
        let enable = r#"[["routing_strategy","latency-based-routing"]]"#;
        catalog.update_settings(enable).unwrap();
        catalog.update_settings(initial).unwrap();
        let bad = r#"[["timeout","bad"],["routing_strategy_args",{"ttl":92}]]"#;
        catalog.update_settings(bad).unwrap_err();
        let settings = values(&catalog.get_settings().unwrap());
        let Some(Json::Text(args)) = settings.get("routing_strategy_args") else {
            panic!("expected latency args");
        };
        assert_eq!(values(args).get("ttl"), Some(&parse("42.0")));
        catalog
            .update_settings(r#"[["routing_strategy_args",{"ttl":123,"max_latency_list_size":2}]]"#)
            .unwrap();
        let next = values(&catalog.get_settings().unwrap());
        let Some(Json::Text(revised)) = next.get("routing_strategy_args") else {
            panic!("expected updated latency args");
        };
        assert_eq!(values(revised).get("ttl"), Some(&parse("123.0")));
        assert_eq!(
            values(revised).get("max_latency_list_size"),
            Some(&parse("2"))
        );
        catalog.update_settings(r#"[["routing_strategy_args",{"ttl":24}],["routing_strategy","usage-based-routing-v2"]]"#).unwrap();
        let selected = catalog.target.dispatch.state().selector.unwrap();
        assert_eq!(
            selected.args,
            SelectorArgs::Usage(UsageArgs { ttl_seconds: 24 })
        );
    });
}

#[test]
fn catalog_lar1() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let rows = r#"[{"model_name":"red","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"a","type":"cloud-smart"}},{"model_name":"red","litellm_params":{"model":"openai/gpt-4o-mini"},"model_info":{"id":"b","type":"deep"}}]"#;
        catalog.set_model_list(rows).unwrap();
        catalog.update_settings(r#"[["routing_strategy","lar1"],["routing_strategy_args",{"confidence_threshold_high":0.9}]]"#).unwrap();
        assert_eq!(catalog.target.strategy.wire_name(), "lar1");
        let group = r#"[["routing_groups",[{"group_name":"pool","models":["red"],"routing_strategy":"simple-shuffle"}]]]"#;
        catalog.update_settings(group).unwrap();
        let request = r#"{"model":"pool","request_kwargs":{"metadata":{"lar1":{"confidence":0.8}},"routing_strategy":"simple-shuffle","_router_weights":{"pool":{"a":1}}}}"#;
        let refusal = catalog.available_deployment(py, request).unwrap_err();
        assert!(refusal.is_instance_of::<PyNotImplementedError>(py));
        let medium_tier = select_async(&catalog, request).unwrap();
        assert_eq!(medium_tier, catalog.deployment(r#""a""#).unwrap());
        catalog
            .update_settings(r#"[["routing_strategy_args",{"confidence_threshold_high":0.6}]]"#)
            .unwrap();
        let high_tier = select_async(&catalog, request).unwrap();
        assert_eq!(high_tier, catalog.deployment(r#""b""#).unwrap());
    });
}

#[test]
fn catalog_registration() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let shared = Arc::clone(&catalog.target.data.live.router);
        let before = shared.live_snapshot();
        let groups = catalog.model_access_groups("null", "null", "null").unwrap();
        assert_eq!(groups, r#"{"staff":["red"]}"#);
        let info = DiscoveredDeploymentModelInfo {
            catalog: shared.catalog_snapshot(),
            index: 0,
            limits: TokenLimits::default(),
        };
        shared.discovery.store("a", info.clone());
        catalog.add_deployment(ROW).unwrap();
        let registered = shared.live_snapshot();
        let updated = catalog.model_access_groups("null", "null", "null").unwrap();
        assert_eq!(
            values(&updated).get("staff"),
            Some(&parse(r#"["red","blue"]"#))
        );
        assert!(!Arc::ptr_eq(&before, &registered));
        assert!(shared.discovery.get("a").is_some());
        assert_eq!(catalog.add_deployment(ROW).unwrap(), "null");
        assert!(Arc::ptr_eq(&registered, &shared.live_snapshot()));
        catalog.delete_deployment(r#""a""#).unwrap();
        assert!(Arc::ptr_eq(&registered, &shared.live_snapshot()));
        assert!(shared.discovery.get("a").is_none());
        shared.discovery.store("b", info);
        catalog.set_model_list(&format!("[{ROW}]")).unwrap();
        assert!(shared.discovery.get("b").is_none());
        let attributes: (Vec<JsonObject>, Vec<String>, JsonObject) =
            serde_json::from_str(&catalog.attributes().unwrap()).unwrap();
        assert_eq!(attributes.1, ["blue"]);
        assert_eq!(attributes.0[0].get("tag"), Some(&parse(r#""pool""#)));
    });
}

#[test]
fn catalog_live_groups() {
    Python::initialize();
    Python::attach(|py| {
        let handle = router(py);
        let mut catalog = build(&handle.borrow(), r#"{"allowed_fails":8}"#).unwrap();
        let groups = r#"[["routing_groups",[{"group_name":"blue","models":["red"],"routing_strategy":"simple-shuffle"}]]]"#;
        catalog.update_settings(groups).unwrap();
        let before = catalog.get_settings().unwrap();
        let invalid = r#"[["routing_groups",[{"group_name":"invalid","models":["red"],"routing_strategy":"latency-based-routing","routing_strategy_args":{"ttft_percentile":2}}]]]"#;
        let error = catalog.update_settings(invalid).unwrap_err();
        assert!(error.is_instance_of::<NativeError>(py));
        assert_eq!(catalog.get_settings().unwrap(), before);
        let request = r#"{"model":"blue"}"#;
        let member = catalog.available_deployment(py, request).unwrap();
        assert_eq!(member, catalog.deployment(r#""a""#).unwrap());
        let added = catalog.add_deployment(ROW).unwrap();
        assert_eq!(catalog.available_deployment(py, request).unwrap(), added);
        catalog.delete_deployment(r#""b""#).unwrap();
        assert_eq!(catalog.available_deployment(py, request).unwrap(), member);
    });
}

#[test]
fn catalog_alias_shadowing() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let pairs = r#"[["routing_groups",[{"group_name":"pool","models":["red"],"routing_strategy":"simple-shuffle"}]],["model_group_alias",{"pool":"red"}]]"#;
        catalog.update_settings(pairs).unwrap();
        assert_eq!(catalog.model_names("null").unwrap(), r#"["pool","red"]"#);
        catalog
            .add_deployment(&ROW.replace("blue", "os.environ/BLUE"))
            .unwrap();
        let literal = r#"[["model_group_alias",{"nick":"os.environ/BLUE"}]]"#;
        catalog.update_settings(literal).unwrap();
        let rows = catalog.model_list(r#""nick""#, "null").unwrap();
        assert!(rows.contains("gpt-4o-mini"));
        let selected = select_async(&catalog, r#"{"model":"nick"}"#).unwrap();
        assert_eq!(selected, catalog.deployment(r#""b""#).unwrap());
    });
}

#[test]
fn catalog_request_fields() {
    let json = r#"{"model":"red","messages":[{"role":"user","content":"hey"}],"input":"first","request_kwargs":{"input":"other","system":"test","instructions":"guide","allowed_model_region":"eu","tools":[{}],"response_format":{},"_target_order":4,"_router_weights":{"red":{"a":1}},"metadata":{"lar1":{"confidence":0.8}}}}"#;
    let request: Selection = decode(json).unwrap();
    let mut options = request.request_kwargs.unwrap();
    let facts = options.inputs(request.messages, request.input);
    assert_eq!(
        facts.messages,
        Some(vec![parse(r#"{"role":"user","content":"hey"}"#)])
    );
    assert_eq!(facts.input, Some(parse(r#""first""#)));
    assert_eq!(facts.system, Some(parse(r#""test""#)));
    assert_eq!(facts.instructions.as_deref(), Some("guide"));
    assert_eq!(facts.allowed_model_region.as_deref(), Some("eu"));
    assert_eq!(facts.tools, vec![parse("{}")]);
    assert!(facts.response_format);
    assert_eq!(facts.target_order, Some(4));
    let metadata = options.metadata().unwrap();
    assert_eq!(metadata.confidence.to_string(), "0.8");
    assert!(options.weights.unwrap()["red"].contains_key("a"));
}

#[test]
fn catalog_selection_controls() {
    let json = r#"{"model":"red","request_kwargs":{"_excluded_deployment_ids":["a"],"_retry_skipped_deployment_ids":["b"],"routing_strategy":"simple-shuffle","metadata":{"user_api_key_team_id":"one","user_api_key_auth":{"user_role":"proxy_admin","models":["staff",7,"free"],"team_models":[true,"other"]}},"litellm_metadata":{"user_api_key_team_id":"two"}}}"#;
    let request: Selection = decode(json).unwrap();
    let options = request.request_kwargs.unwrap();
    assert_eq!(options.authority().team_id, Some("one"));
    assert!(options.authority().proxy_admin);
    let grants = options.grants("metadata").unwrap();
    assert_eq!(grants.models, ["staff", "free"]);
    assert_eq!(grants.team_models, ["other"]);
    assert!(options.grants("litellm_metadata").is_none());
    let ordinary: Selection = decode(&json.replace("proxy_admin", "user")).unwrap();
    assert!(!ordinary.request_kwargs.unwrap().authority().proxy_admin);
    assert_eq!(options.excluded.unwrap(), ["a"]);
    assert_eq!(options.skipped.unwrap(), ["b"]);
    assert_eq!(options.routing_strategy.as_deref(), Some("simple-shuffle"));
}

#[test]
fn catalog_fallback_and_wildcard() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        catalog
            .update_settings(r#"[["fallbacks",[{"*":["red"]}]]]"#)
            .unwrap();
        let fallback = catalog
            .available_deployment(py, r#"{"model":"unlisted"}"#)
            .unwrap();
        assert_eq!(fallback, catalog.deployment(r#""a""#).unwrap());
        catalog.update_settings(r#"[["fallbacks",[]]]"#).unwrap();
        let wildcard = ROW
            .replace("blue", "openai/*")
            .replace("openai/gpt-4o-mini", "openai/*");
        catalog.set_model_list(&format!("[{wildcard}]")).unwrap();
        let matched = values(
            &catalog
                .available_deployment(py, r#"{"model":"gpt-4o"}"#)
                .unwrap(),
        );
        let Some(Json::Object(info)) = matched.get("model_info") else {
            panic!("missing model_info");
        };
        assert_eq!(info.get("id"), Some(&parse(r#""b""#)));
    });
}

#[test]
fn catalog_registration_metadata() {
    Python::initialize();
    Python::attach(|py| {
        let handle = router(py);
        let shared = handle.borrow().endpoints.source.current().unwrap();
        let catalog = build(&handle.borrow(), "{}").unwrap();
        let live = &catalog.target.data.live;
        let snapshot = shared.live_snapshot();
        let record = shared.model_info("gpt-4o", None).unwrap();
        assert!(record.contains_key("max_input_tokens"));
        assert!(snapshot.metadata_caches.full.cache_info().currsize > 0);
        live.clear_caches();
        assert_eq!(snapshot.metadata_caches.full.cache_info().currsize, 0);
        let registry = shared.registry.lock().unwrap();
        let mut keys = ModelCostKeys::default();
        let read = live
            .get_model_info("gpt-4o", &registry.model_cost, &mut keys)
            .now_or_never()
            .unwrap()
            .unwrap();
        assert_eq!(read.get("max_input_tokens"), record.get("max_input_tokens"));
        drop(registry);
        let fetch = live
            .get_model_cost_map("https://example.invalid", 1)
            .now_or_never();
        assert!(matches!(fetch, Some(Err(NoFetchError))));
    });
}

#[test]
fn catalog_rejections() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let strategy = catalog
            .update_settings(r#"[["routing_strategy","bad"]]"#)
            .unwrap_err();
        assert!(strategy.is_instance_of::<NativeError>(py));
        let unknown = ROW.replace("openai/gpt-4o-mini", "unlisted_vendor_xyz/missing");
        let provider = catalog.add_deployment(&unknown).unwrap_err();
        assert!(provider.is_instance_of::<NativeError>(py));
        let window = r#"[{"model_name":"blue","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"access_windows":[{}]}}]"#;
        let access = catalog.set_model_list(window).unwrap_err();
        assert!(access.is_instance_of::<NativeError>(py));
        let malformed = r#"[{"model_name":"blue","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"supported_environments":"wrong"}}]"#;
        let environment = catalog.set_model_list(malformed).unwrap_err();
        assert!(environment.is_instance_of::<NativeError>(py));
        assert_eq!(catalog.model_names("null").unwrap(), r#"["red"]"#);
    });
}

#[test]
fn catalog_priority_settings() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let groups = r#"[{"group_name":"pool","models":["red"],"routing_strategy":"priority","model_priorities":{"red":1},"routing_strategy_args":null}]"#;
        let update = format!(r#"[["routing_groups",{groups}]]"#);
        catalog.update_settings(&update).unwrap();
        let settings = values(&catalog.get_settings().unwrap());
        assert_eq!(settings.get("routing_groups"), Some(&parse(groups)));
        let alias = r#"["model_group_alias",{"nick":"red"}]"#;
        let conflict = groups.replace("pool", "nick");
        let pairs = format!(r#"[["routing_groups",{conflict}],{alias}]"#);
        let failure = catalog.update_settings(&pairs).unwrap_err();
        assert!(failure.to_string().contains("Priority routing group"));
        let active = values(&catalog.get_settings().unwrap());
        assert_eq!(active.get("routing_groups"), Some(&parse(groups)));
        let remove = r#"["model_group_alias",null]"#;
        let next = format!(r#"[{remove},["routing_groups",{conflict}]]"#);
        catalog.update_settings(&next).unwrap();
        let current = catalog.target.data.live.router.indexes_snapshot();
        assert!(current.routing_groups.is_priority_group("nick"));
        catalog.update_settings(&update).unwrap();
        let shadow = ROW.replace("blue", "pool");
        catalog.add_deployment(&shadow).unwrap();
        let strategy = r#"[["routing_strategy","usage-based-routing"]]"#;
        let collision = catalog.update_settings(strategy).unwrap_err();
        assert!(collision.to_string().contains("Priority routing group"));
        let request = r#"{"model":"pool"}"#;
        let real = catalog.available_deployment(py, request).unwrap();
        assert_eq!(real, catalog.deployment(r#""b""#).unwrap());
        catalog.delete_deployment(r#""b""#).unwrap();
        let restored = values(&catalog.available_deployment(py, request).unwrap());
        assert_eq!(restored.get("model_name"), Some(&parse(r#""red""#)));
        let Some(Json::Object(params)) = restored.get("litellm_params") else {
            panic!("missing priority parameters");
        };
        assert_eq!(params.get("order"), Some(&parse("1")));
    });
}

#[test]
fn catalog_access_filter() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let other = ROW.replace("blue", "red").replace("staff", "other");
        let added = catalog.add_deployment(&other).unwrap();
        let weighted = r#"{"model":"red","request_kwargs":{"metadata":{"user_api_key_auth":{"models":["staff"]}},"_router_weights":{"red":{"b":1}}}}"#;
        let first = catalog.deployment(r#""a""#).unwrap();
        assert_eq!(select_async(&catalog, weighted).unwrap(), first);
        let team = weighted
            .replace("metadata", "litellm_metadata")
            .replace("models", "team_models");
        assert_eq!(catalog.available_deployment(py, &team).unwrap(), first);
        let direct = weighted.replace("staff", "red");
        assert_eq!(select_async(&catalog, &direct).unwrap(), added);
        let private = r#"{"model_name":"blue","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"c","team_id":"team","team_public_model_name":"public"}}"#;
        let row = catalog.add_deployment(private).unwrap();
        let missing = r#"{"model":"public","request_kwargs":{"metadata":{"user_api_key_auth":{"user_role":"proxy_admin"}}}}"#;
        assert_eq!(catalog.available_deployment(py, missing).unwrap(), row);
        let error = select_async(&catalog, missing).unwrap_err();
        assert!(error.to_string().contains("RouterRateLimitError"));
        let named = missing.replace(r#""metadata""#, r#""model":"public","metadata""#);
        assert_eq!(select_async(&catalog, &named).unwrap(), row);
    });
}

#[test]
fn catalog_count_disabled() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let disabled = r#"{"model":"red","input":"many words","disable_token_counter":true}"#;
        let rows = r#"[{"model_name":"red","litellm_params":{"model":"openai/gpt-4o","tpm":1},"model_info":{"id":"a"}}]"#;
        catalog.set_model_list(rows).unwrap();
        catalog
            .update_settings(r#"[["routing_strategy","latency-based-routing"]]"#)
            .unwrap();
        let selected = catalog.available_deployment(py, disabled).unwrap();
        assert_eq!(select_async(&catalog, disabled).unwrap(), selected);
    });
}

const USAGE_ROWS: &str = r#"[{"model_name":"red","litellm_params":{"model":"openai/gpt-4o","tpm":1},"model_info":{"id":"a"}},{"model_name":"red","litellm_params":{"model":"openai/gpt-4o-mini","tpm":1000},"model_info":{"id":"b"}}]"#;

#[test]
fn catalog_usage_limit() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        catalog.set_model_list(USAGE_ROWS).unwrap();
        let change = r#"[["routing_strategy","usage-based-routing"]]"#;
        catalog.update_settings(change).unwrap();
        let request = r#"{"model":"red","input":"a request with many words"}"#;
        let answer = catalog.available_deployment(py, request).unwrap();
        assert_eq!(answer, catalog.deployment(r#""b""#).unwrap());
        let exact = catalog
            .available_deployment(py, r#"{"model":"red","input":"hello","request_kwargs":{"tools":[{}],"instructions":"ignored by the selector"}}"#)
            .unwrap();
        assert_eq!(exact, catalog.deployment(r#""a""#).unwrap());
        let indirect = r#"{"model":"red","request_kwargs":{"input":"many words"}}"#;
        assert_eq!(catalog.available_deployment(py, indirect).unwrap(), exact);
        let chat = r#"{"model":"red","messages":[{"role":"user","content":"several words"}]}"#;
        assert_eq!(catalog.available_deployment(py, chat).unwrap(), answer);
        let both = r#"{"model":"red","messages":[],"input":"several words"}"#;
        assert_eq!(catalog.available_deployment(py, both).unwrap(), exact);
        catalog.delete_deployment(r#""b""#).unwrap();
        let latency = r#"[["routing_strategy","latency-based-routing"]]"#;
        catalog.update_settings(latency).unwrap();
        let pinned = r#"{"model":"red","input":"many words","request_kwargs":{"_encrypted_content_affinity_pinned":true}}"#;
        assert_eq!(select_async(&catalog, pinned).unwrap(), exact);
        let sync = catalog.available_deployment(py, pinned).unwrap_err();
        assert!(sync.to_string().contains("RouterRateLimitError"));
        let error = catalog.available_deployment(py, request).unwrap_err();
        assert!(error.to_string().contains("RouterRateLimitError"));
        let fallback = r#"[["routing_strategy","simple-shuffle"],["fallbacks",[{"*":["red"]}]],["routing_groups",[{"group_name":"pool","models":["red"],"routing_strategy":"latency-based-routing"}]]]"#;
        catalog.update_settings(fallback).unwrap();
        let unknown = request.replace("red", "unknown");
        let limit = catalog.available_deployment(py, &unknown).unwrap_err();
        assert!(limit.to_string().contains("RouterRateLimitError"));
        assert_eq!(select_async(&catalog, &unknown).unwrap(), exact);
    });
}

#[rstest]
#[case::excluded(
    r#"{"model":"missing","request_kwargs":{"_excluded_deployment_ids":["a"]}}"#,
    "red",
    &["a"]
)]
#[case::over_tpm(r#"{"model":"missing","input":"many words"}"#, "missing", &[])]
fn catalog_async_fallback_limit(#[case] request: &str, #[case] model: &str, #[case] ids: &[&str]) {
    let settings =
        r#"[["routing_strategy","latency-based-routing"],["fallbacks",[{"*":["red"]}]]]"#;
    let probe = r#"{"model":"missing","input":"hello"}"#;
    let details = latency_rejection("a", settings, probe, request);
    assert_eq!(details.0, model);
    assert_eq!(details.4, ids);
}

#[rstest]
#[case::group("red", r#"{"model":"red","input":"many words"}"#)]
#[case::specific(
    "openai/gpt-4o",
    r#"{"model":"openai/gpt-4o","specific_deployment":true,"input":"many words"}"#
)]
fn catalog_id_precedence(#[case] id: &str, #[case] request: &str) {
    let latency = r#"[["routing_strategy","latency-based-routing"]]"#;
    let probe = request.replace("many words", "hello");
    let details = latency_rejection(id, latency, &probe, request);
    assert_eq!(details.0, id);
}

#[rstest]
#[case::member(r#"{"model":"red"}"#)]
#[case::fallback(r#"{"model":"missing"}"#)]
fn catalog_group_without_selector(#[case] request: &str) {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let change = r#"[["fallbacks",[{"*":["red"]}]],["routing_groups",[{"group_name":"pool","models":["red"],"routing_strategy":"lar1"}]]]"#;
        catalog.update_settings(change).unwrap();
        let sync = catalog.available_deployment(py, request).unwrap_err();
        let asynchronous = select_async(&catalog, r#"{"model":"red"}"#).unwrap_err();
        let message = rate_limit_message(py, &sync);
        assert_eq!(rate_limit_message(py, &asynchronous), message);
        let details: LimitDetails = decode(&message).unwrap();
        assert_eq!(details.0, "red");
        assert_eq!(details.4, ["a"]);
    });
}

#[rstest]
#[case::simple_shuffle(Strategy::SimpleShuffle)]
#[case::least_busy(Strategy::LeastBusy)]
fn catalog_token_bypass(#[case] mode: Strategy) {
    Python::initialize();
    Python::attach(|py| {
        let catalog = fixture(py);
        let live = &catalog.target.data.live;
        let held = live.admission.try_acquire_many(4).unwrap();
        let request: Selection = decode(r#"{"model":"red","input":"hello"}"#).unwrap();
        let mut options = request.request_kwargs.unwrap_or_default();
        let facts = options.inputs(None, request.input);
        assert_eq!(
            count(live, &facts, mode).now_or_never().unwrap().unwrap(),
            None
        );
        drop(held);
    });
}

#[test]
fn catalog_token_admission() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        catalog
            .update_settings(r#"[["routing_strategy","usage-based-routing"]]"#)
            .unwrap();
        catalog.set_model_list(USAGE_ROWS).unwrap();
        let live = &catalog.target.data.live;
        assert_eq!(live.waiters.available_permits(), 2);
        assert_eq!(live.timeout, Duration::from_secs(10));
        let admission = &live.admission;
        assert_eq!(admission.available_permits(), 4);
        let input = r#"{"model":"red","input":"a request with many words"}"#;
        let first = Picker::new(&catalog, decode(input).unwrap()).unwrap();
        let second = Picker::new(&catalog, decode(input).unwrap()).unwrap();
        get_runtime().block_on(async {
            let held = admission.acquire_many(4).await.unwrap();
            let mut left = pin!(first.select(false).unwrap());
            let mut right = pin!(second.select(false).unwrap());
            assert!(left.as_mut().now_or_never().is_none());
            assert!(right.as_mut().now_or_never().is_none());
            assert_eq!(live.waiters.available_permits(), 0);
            let rejected = Picker::new(&catalog, decode(input).unwrap()).unwrap();
            let error = rejected.select(false).unwrap().await.unwrap_err();
            assert!(error.to_string().contains("token counter overloaded"));
            drop(held);
            // Both futures queued for admission before submitting any work to the blocking pool.
            assert_eq!(admission.available_permits(), 2);
            let expected = catalog.deployment(r#""b""#).unwrap();
            assert_eq!(left.await.unwrap(), expected);
            assert_eq!(right.await.unwrap(), expected);
            assert_eq!(admission.available_permits(), 4);
        });
        admission_timeout(&mut catalog);
    });
}

#[test]
fn catalog_async_tags() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let rows = r#"[{"model_name":"multi","litellm_params":{"model":"openai/gpt-4o","tags":["red"],"order":1},"model_info":{"id":"a"}},{"model_name":"multi","litellm_params":{"model":"openai/gpt-4o-mini","tags":["green"],"order":2},"model_info":{"id":"b"}}]"#;
        catalog.set_model_list(rows).unwrap();
        catalog
            .update_settings(r#"[["enable_tag_filtering",true],["tag_routing_prefix","route:"]]"#)
            .unwrap();
        let input = r#"{"model":"multi","request_kwargs":{"metadata":{"tags":["route:green"]}}}"#;
        let chosen = select_async(&catalog, input).unwrap();
        assert_eq!(chosen, catalog.deployment(r#""b""#).unwrap());
        let unknown = input.replace("green", "unknown");
        let error = select_async(&catalog, &unknown).unwrap_err();
        assert!(error.to_string().contains("tags configuration"));
        let legacy = r#"[["routing_strategy","usage-based-routing"]]"#;
        catalog.update_settings(legacy).unwrap();
        let answer = select_async(&catalog, input).unwrap();
        assert_eq!(answer, catalog.deployment(r#""a""#).unwrap());
    });
}

#[test]
fn catalog_group_tag_policy() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let policy = r#"{"model_name":"red","litellm_params":{"model":"openai/gpt-4o-mini"},"model_info":{"id":"b","blocked":true,"enable_tag_filtering":true}}"#;
        catalog.add_deployment(policy).unwrap();
        let input = r#"{"model":"red","request_kwargs":{"metadata":{"tags":["missing"]}}}"#;
        let error = select_async(&catalog, input).unwrap_err();
        assert!(error.to_string().contains("tags configuration"));
        catalog.delete_deployment(r#""b""#).unwrap();
        let disabled = policy.replace("filtering\":true", "filtering\":false");
        catalog.add_deployment(&disabled).unwrap();
        catalog
            .update_settings(r#"[["enable_tag_filtering",true]]"#)
            .unwrap();
        let row = select_async(&catalog, input).unwrap();
        assert_eq!(row, catalog.deployment(r#""a""#).unwrap());
        let virtual_group = r#"[["routing_groups",[{"group_name":"pool","models":["red"],"routing_strategy":"simple-shuffle"}]],["model_group_alias",{"nick":"pool"}]]"#;
        catalog.update_settings(virtual_group).unwrap();
        let alias = input.replace("red", "nick");
        let mismatch = select_async(&catalog, &alias).unwrap_err();
        assert!(mismatch.to_string().contains("tags configuration"));
        let provider = r#"[["model_group_alias",{"openai/gpt-4o":"red"}]]"#;
        catalog.update_settings(provider).unwrap();
        let specific = r#"{"model":"openai/gpt-4o","specific_deployment":true,"request_kwargs":{"metadata":{"tags":["missing"]}}}"#;
        let err = select_async(&catalog, specific).unwrap_err();
        assert!(err.to_string().contains("tags configuration"));
    });
}

#[test]
fn catalog_unsupported_override() {
    Python::initialize();
    Python::attach(|py| {
        let catalog = fixture(py);
        let logging = py.import("logging").unwrap();
        let logger = logging
            .call_method1("getLogger", ("LiteLLM Router",))
            .unwrap();
        let file = py.import("io").unwrap().call_method0("StringIO").unwrap();
        let handler = logging.call_method1("StreamHandler", (&file,)).unwrap();
        logger.call_method1("addHandler", (&handler,)).unwrap();
        let request = r#"{"model":"red","request_kwargs":{"routing_strategy":"lar1"}}"#;
        let absent = request.replace("red", "missing");
        catalog.available_deployment(py, &absent).unwrap_err();
        let quiet: String = file.call_method0("getvalue").unwrap().extract().unwrap();
        assert!(quiet.is_empty());
        let failure = select_async(&catalog, &absent).unwrap_err();
        assert!(failure.to_string().contains("BadRequestError"));
        let early: String = file.call_method0("getvalue").unwrap().extract().unwrap();
        assert!(early.contains("lar1"));
        file.call_method1("seek", (0_u32,)).unwrap();
        file.call_method0("truncate").unwrap();
        let answer = catalog.available_deployment(py, request).unwrap();
        logger.call_method1("removeHandler", (handler,)).unwrap();
        assert_eq!(answer, catalog.deployment(r#""a""#).unwrap());
        let warning: String = file.call_method0("getvalue").unwrap().extract().unwrap();
        assert!(warning.contains("Ignoring per-request routing_strategy override"));
        assert!(warning.contains("lar1"));
        assert!(warning.contains("simple-shuffle"));
    });
}

#[test]
fn catalog_alias_cooldown() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let live = Arc::get_mut(&mut catalog.target.data.live).unwrap();
        live.services = Arc::new(Cooling);
        catalog
            .add_deployment(&ROW.replace("blue", "purple"))
            .unwrap();
        let fallback = r#"[["routing_strategy","cost-based-routing"],["fallbacks",[{"*":["red"]}]],["model_group_alias",{"red":"purple"}]]"#;
        catalog.update_settings(fallback).unwrap();
        let request = r#"{"model":"missing"}"#;
        let error = catalog.available_deployment(py, request).unwrap_err();
        let details: LimitDetails = decode(&rate_limit_message(py, &error)).unwrap();
        assert_eq!(details.0, "red");
        assert_eq!(details.4, ["a"]);
        assert_eq!(details.1.to_bits(), 5.0_f64.to_bits());
    });
}

#[test]
fn catalog_async_cooldown() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let live = Arc::get_mut(&mut catalog.target.data.live).unwrap();
        live.services = Arc::new(Cooling);
        catalog.add_deployment(ROW).unwrap();
        let error = select_async(&catalog, r#"{"model":"blue"}"#).unwrap_err();
        let message = rate_limit_message(py, &error);
        assert_eq!(parse(&message), parse(r#"["blue",19.0,false,["b"],["b"]]"#));
        let settings = r#"[["routing_groups",[{"group_name":"pool","models":["blue"],"routing_strategy":"simple-shuffle"}]]]"#;
        catalog.update_settings(settings).unwrap();
        let group = r#"{"model":"pool"}"#;
        let direct = catalog.available_deployment(py, group).unwrap_err();
        let awaited = select_async(&catalog, group).unwrap_err();
        let details = rate_limit_message(py, &direct);
        assert_eq!(details, rate_limit_message(py, &awaited));
        assert_eq!(parse(&details), parse(r#"["pool",5.0,false,["b"],[]]"#));
    });
}

#[rstest]
#[case::missing("missing", "BadRequestError", "400")]
#[case::paused("a", "ServiceUnavailableError", "503")]
#[case::exhausted("red", "RouterRateLimitError", "null")]
fn catalog_route_errors(#[case] model: &str, #[case] kind: &str, #[case] status: &str) {
    let paused = r#"[{"model_name":"red","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"a","blocked":true}}]"#;
    let payload = support::selection_failure(paused, model);
    assert_eq!(payload.get("type"), Some(&Json::Text(kind.to_owned())));
    assert_eq!(payload.get("status_code"), Some(&parse(status)));
    if model == "a" {
        assert_eq!(payload.get("model"), Some(&parse(r#""openai/gpt-4o""#)));
    }
}

#[test]
fn catalog_sync_restrictions() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let input = r#"{"model":"red"}"#;
        catalog
            .update_settings(r#"[["routing_strategy","lar1"]]"#)
            .unwrap();
        let refusal = catalog.available_deployment(py, input).unwrap_err();
        assert!(refusal.is_instance_of::<PyNotImplementedError>(py));
        catalog
            .update_settings(r#"[["routing_strategy","cost-based-routing"]]"#)
            .unwrap();
        assert_eq!(
            catalog
                .available_deployment(py, r#"{"model":"a"}"#)
                .unwrap(),
            catalog.deployment(r#""a""#).unwrap()
        );
        let limit = catalog.available_deployment(py, input).unwrap_err();
        let details: LimitDetails = decode(&rate_limit_message(py, &limit)).unwrap();
        assert_eq!(details.0, "red");
        assert!(!details.2);
        assert!(details.3.is_empty());
        assert_eq!(details.4, ["a"]);
    });
}

#[test]
fn catalog_dependencies() {
    Python::initialize();
    Python::attach(|py| {
        let mut catalog = fixture(py);
        let live = Arc::get_mut(&mut catalog.target.data.live).unwrap();
        live.new_id = || "generated".to_owned();
        live.random = || checked(Err("random source unavailable"));
        let row = r#"{"model_name":"red","litellm_params":{"model":"openai/gpt-4o-mini"}}"#;
        let added = catalog.add_deployment(row).unwrap();
        assert_eq!(catalog.deployment(r#""generated""#).unwrap(), added);
        let failure = catalog
            .available_deployment(py, r#"{"model":"red"}"#)
            .unwrap_err();
        assert!(failure.to_string().contains("random source unavailable"));
    });
}

#[rstest]
#[case::group("red", "red")]
#[case::id("a", "openai/gpt-4o")]
fn catalog_reservation(#[case] id: &str, #[case] expected: &str) {
    let rows = r#"[{"model_name":"red","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"key","access_windows":[{"start":"00:00","end":"12:00","timezone":"UTC","team_ids":["team"]},{"start":"12:00","end":"00:00","timezone":"UTC","team_ids":["team"]}]}}]"#;
    let denied = support::selection_failure(&rows.replace("key", id), id);
    assert_eq!(denied.get("model"), Some(&Json::Text(expected.to_owned())));
    assert_eq!(denied.get("type"), Some(&parse(r#""BadRequestError""#)));
    assert_eq!(denied.get("status_code"), Some(&parse("400")));
}
