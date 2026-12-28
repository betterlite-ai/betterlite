#![cfg(test)]

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use pyo3::prelude::*;
use rstest::rstest;

use super::NativeRouterCatalog;
use crate::completion::error::NativeError;
use crate::responses::tool_calls::NativeToolCalls;
use crate::router_call::native::NativeRouter;
use crate::router_call::register;

const INITIAL: &str = r#"{"model_list":[{"model_name":"red","litellm_params":{"model":"openai/gpt-4o"},"model_info":{"id":"a","access_groups":["staff"]}}],"timeout":45,"num_retries":4}"#;
const ROW: &str = r#"{"model_name":"blue","litellm_params":{"model":"openai/gpt-4o-mini"},"model_info":{"id":"b","access_groups":["staff","all"]},"tag":"pool"}"#;

fn router(py: Python<'_>) -> Bound<'_, NativeRouter> {
    let module = PyModule::new(py, "catalog_test").unwrap();
    register(&module).unwrap();
    assert!(module.hasattr("NativeRouterCatalog").unwrap());
    let tools = Bound::new(py, NativeToolCalls::new().unwrap()).unwrap();
    let class = module.getattr("NativeRouter").unwrap();
    class
        .call1((INITIAL, tools))
        .unwrap()
        .cast_into::<NativeRouter>()
        .unwrap()
}

fn parse(body: &str) -> Json {
    serde_json::from_str(body).unwrap()
}

fn values(body: &str) -> JsonObject {
    serde_json::from_str(body).unwrap()
}

#[test]
fn catalog_reads() {
    Python::initialize();
    Python::attach(|py| {
        let handle = router(py);
        let catalog = NativeRouterCatalog::new(&handle.borrow()).unwrap();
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
        let catalog = NativeRouterCatalog::new(&handle.borrow()).unwrap();
        let other = NativeRouterCatalog::new(&handle.borrow()).unwrap();
        let added = catalog.add_deployment(ROW).unwrap();
        assert_eq!(values(&added).get("tag"), Some(&parse(r#""pool""#)));
        assert_eq!(other.deployment(r#""b""#).unwrap(), added);
        assert_eq!(catalog.add_deployment(ROW).unwrap(), "null");
        assert_eq!(catalog.upsert_deployment(ROW).unwrap(), "null");
        let changed = catalog
            .upsert_deployment(&ROW.replace("blue", "new"))
            .unwrap();
        assert_eq!(other.model_names("null").unwrap(), r#"["red","new"]"#);
        assert_eq!(catalog.delete_deployment(r#""b""#).unwrap(), changed);
        assert_eq!(catalog.delete_deployment(r#""b""#).unwrap(), "null");
        assert_eq!(catalog.set_model_list(&format!("[{ROW}]")).unwrap(), "null");
        assert_eq!(other.model_names("null").unwrap(), r#"["blue"]"#);
        assert_eq!(other.has_model_id(r#""a""#).unwrap(), "false");
        assert_eq!(
            other
                .model_access_groups("null", r#""all""#, "null")
                .unwrap(),
            r#"{"all":["blue"]}"#
        );
        let selected = values(
            &other
                .available_deployment(py, r#"{"model":"blue","input":"hello"}"#)
                .unwrap(),
        );
        assert_eq!(selected.get("model_name"), Some(&parse(r#""blue""#)));
    });
}

#[test]
fn catalog_settings() {
    Python::initialize();
    Python::attach(|py| {
        let handle = router(py);
        let mut catalog = NativeRouterCatalog::new(&handle.borrow()).unwrap();
        let initial = values(&catalog.get_settings().unwrap());
        assert_eq!(initial.get("num_retries"), Some(&parse("4")));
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
    Python::attach(|py| {
        let handle = router(py);
        let instance = NativeRouterCatalog::new(&handle.borrow()).unwrap();
        let catalog = Bound::new(py, instance).unwrap();
        let error = catalog.call_method1(method, (input,)).unwrap_err();
        assert!(error.is_instance_of::<NativeError>(py));
        let payload = error.value(py).str().unwrap().to_string();
        assert_eq!(
            values(&payload).get("type"),
            Some(&parse(r#""ValueError""#))
        );
    });
}
