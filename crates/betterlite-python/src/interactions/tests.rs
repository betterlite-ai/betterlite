#![cfg(test)]
use super::{NativeInteractionsError, NativeInteractionsSession, parse, register};
use pyo3::prelude::*;
#[test]
fn native_registration() {
    Python::initialize();
    Python::attach(|py| {
        let module = PyModule::new(py, "probe").unwrap();
        register(&module).unwrap();
        assert!(module.hasattr("NativeInteractionsSession").unwrap());
        assert!(module.hasattr("NativeInteractionsStream").unwrap());
        assert!(module.hasattr("NativeInteractionsError").unwrap());
    });
}
#[test]
fn request_files_refused() {
    assert!(parse("{}", &[vec![1_u8]]).is_err());
    let accepted = parse("{}", &[]).unwrap();
    assert!(accepted.extra_headers.is_empty());
}

#[test]
fn no_target_reaches_native_create() {
    Python::initialize();
    Python::attach(|py| {
        let session = NativeInteractionsSession::new(py, "{}").unwrap();
        let error = session
            .create(py, r#"{"api_key":"test-key","input":"hello"}"#, Vec::new())
            .unwrap_err();
        assert!(error.is_instance_of::<NativeInteractionsError>(py));
        let message = error.value(py).to_string();
        assert!(message.contains("model"));
        assert!(message.contains("agent"));
    });
}
