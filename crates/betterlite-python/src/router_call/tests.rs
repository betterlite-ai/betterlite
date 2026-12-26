#![cfg(test)]

use pyo3::prelude::*;

use super::register;

#[test]
fn register_adds_the_router_classes() {
    Python::initialize();
    Python::attach(|py| {
        let module = PyModule::new(py, "router_call_test").unwrap();
        register(&module).unwrap();
        assert!(module.hasattr("NativeRouter").unwrap());
        assert!(module.hasattr("NativeRouterChatStream").unwrap());
        assert!(module.hasattr("NativeRouterMessagesStream").unwrap());
    });
}
