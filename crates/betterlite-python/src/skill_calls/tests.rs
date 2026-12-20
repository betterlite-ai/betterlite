#![cfg(test)]

use indexmap::IndexMap;
use pyo3::prelude::*;
use pyo3_async_runtimes::tokio::get_runtime;

use betterlite_core::api::skills::get_delete::error::SkillAction;
use betterlite_error::error::class_message;
use betterlite_models::decisions::Json;
use betterlite_sdk::call_wrapper::error::{class_name, class_status};
use betterlite_test_ports::refused_port::RefusedPort;

use super::error::{NO_DATABASE, SkillFailure};
use super::session::{Mode, SkillCore};

fn arguments(text: &str) -> IndexMap<String, Json> {
    serde_json::from_str(text).unwrap()
}

fn core() -> SkillCore {
    SkillCore::build(r#"{"environment":{}}"#).ok().unwrap()
}

fn refusal(failure: &SkillFailure) -> String {
    assert_eq!(class_name(&failure.class), "InternalServerError");
    assert_eq!(class_status(&failure.class), Some(500));
    let message = class_message(&failure.class);
    assert!(!message.contains(NO_DATABASE), "{message}");
    message
}

#[test]
fn a_get_call_for_an_http_provider_reaches_the_transport() {
    let closed = RefusedPort::bind().unwrap();
    let base = format!("http://{}", closed.address);
    let request = format!(r#"{{"skill_id": "s", "api_key": "sk-test", "api_base": "{base}"}}"#);
    let failure = get_runtime()
        .block_on(core().skill(SkillAction::Get, arguments(&request)))
        .err()
        .unwrap();
    refusal(&failure);
}

#[test]
fn a_create_call_for_an_http_provider_reaches_the_transport() {
    let closed = RefusedPort::bind().unwrap();
    let base = format!("http://{}", closed.address);
    let request =
        format!(r#"{{"display_title": "T", "api_key": "sk-test", "api_base": "{base}"}}"#);
    let failure = get_runtime()
        .block_on(core().execute(Mode::Create, (arguments(&request), Vec::new())))
        .err()
        .unwrap();
    refusal(&failure);
}

#[test]
fn a_list_call_for_an_http_provider_reaches_the_transport() {
    let closed = RefusedPort::bind().unwrap();
    let base = format!("http://{}", closed.address);
    let request = format!(r#"{{"source": "custom", "api_key": "sk-test", "api_base": "{base}"}}"#);
    let failure = get_runtime()
        .block_on(core().execute(Mode::List, (arguments(&request), Vec::new())))
        .err()
        .unwrap();
    refusal(&failure);
}

#[test]
fn a_hosted_call_answers_without_a_database() {
    let request = r#"{"skill_id": "s", "custom_llm_provider": "litellm_proxy"}"#;
    let failure = get_runtime()
        .block_on(core().skill(SkillAction::Get, arguments(request)))
        .err()
        .unwrap();
    assert_eq!(class_name(&failure.class), "APIConnectionError");
    assert!(class_message(&failure.class).contains(NO_DATABASE));
}

#[test]
fn register_adds_the_skill_classes() {
    Python::initialize();
    Python::attach(|py| {
        let module = PyModule::new(py, "probe").unwrap();
        super::register(&module).unwrap();
        assert!(module.hasattr("NativeSkillSession").unwrap());
        assert!(module.hasattr("NativeSkillError").unwrap());
    });
}
