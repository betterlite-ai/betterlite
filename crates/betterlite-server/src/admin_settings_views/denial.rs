use betterlite_error::proxy_exception::ProxyException;
// ast-grep-ignore: no-long-names
use betterlite_error::proxy_exception::model_access_denied::ModelAccessDeniedProxyException;

// litellm's isinstance(exc, ModelAccessDeniedProxyException): betterlite keeps the subclass as its own type
pub trait ModelAccessError {
    // ast-grep-ignore: no-long-names
    fn model_access_denial(&self) -> Option<&ModelAccessDeniedProxyException>;
}

impl ModelAccessError for ProxyException {
    // ast-grep-ignore: no-long-names
    fn model_access_denial(&self) -> Option<&ModelAccessDeniedProxyException> {
        None
    }
}

// ast-grep-ignore: no-long-names
impl ModelAccessError for ModelAccessDeniedProxyException {
    // ast-grep-ignore: no-long-names
    fn model_access_denial(&self) -> Option<&ModelAccessDeniedProxyException> {
        Some(self)
    }
}

// litellm.proxy.proxy_server._log_model_access_denial
pub fn log_model_access_denial(error: &dyn ModelAccessError) {
    let Some(denial) = error.model_access_denial() else {
        return;
    };
    tracing::warn!("{}", denial.sanitized_internal_message());
}
