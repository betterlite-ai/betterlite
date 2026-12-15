#![cfg(test)]

use betterlite_server_guardrails::guardrails::callback_caps::errors::ProxyHookError;
use betterlite_server_ops::hooks::mcp_semantic_filter::ContextWindowError;

use crate::db_object_sync::settings_reloads::semantic_filter::context_window_error;

#[test]
fn semantic_context_window_errors_are_bad_requests() {
    let error = context_window_error(ContextWindowError {
        message: "request exceeds the context window".to_owned(),
    });
    assert!(matches!(
        error,
        ProxyHookError::Http { status: 400, detail }
            if detail.contains("request exceeds the context window")
    ));
}
