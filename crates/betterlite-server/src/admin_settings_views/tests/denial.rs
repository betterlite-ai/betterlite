use betterlite_error::proxy_exception::model_access_denied::ModelAccessDeniedProxyException;
use betterlite_error::proxy_exception::{ExceptionCode, ProxyException, ProxyExceptionInit};

use super::super::denial::log_model_access_denial;
use super::support::capture_logs;

#[test]
fn denial_log_ignores_a_plain_proxy_exception() {
    let (captured, _guard) = capture_logs();
    let exception = ProxyException::new(ProxyExceptionInit::default());
    log_model_access_denial(&exception);
    assert!(captured.contents().is_empty());
}

#[test]
fn denial_log_warns_with_the_sanitized_internal_message() {
    let (captured, _guard) = capture_logs();
    let denial = ModelAccessDeniedProxyException::new(
        String::from("model access denied"),
        String::from("denied for key\r\nsk-secret"),
        String::from("proxy_error"),
        None,
        ExceptionCode::Status(403),
    );
    log_model_access_denial(&denial);
    let text = captured.contents();
    assert!(text.contains("denied for keysk-secret"));
    assert!(!text.contains('\r'));
    assert_eq!(text.trim(), "WARN denied for keysk-secret");
}
