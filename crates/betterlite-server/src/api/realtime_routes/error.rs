use std::collections::BTreeMap;

use betterlite_error::proxy_exception::{
    ExceptionCode, ProxyException, ProxyExceptionInit, openai_error_type_for,
};

// One exception the handler's except block maps, keeping the fields LiteLLM's error helpers read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RealtimeFailure {
    pub(crate) message: String,
    pub(crate) error_type: Option<String>,
    pub(crate) param: Option<String>,
    pub(crate) status: Option<u16>,
}

impl RealtimeFailure {
    pub(crate) const fn internal(message: String) -> Self {
        Self {
            message,
            error_type: None,
            param: None,
            status: None,
        }
    }

    pub(crate) const fn http(status: u16, message: String) -> Self {
        Self {
            message,
            error_type: None,
            param: None,
            status: Some(status),
        }
    }

    // The proxy answers a raised ProxyException: type falls back by status, and "None" is not a value.
    pub(crate) fn proxy_exception(&self) -> ProxyException {
        let status = self.status.unwrap_or(500);
        let carried = self.error_type.as_deref().filter(|value| *value != "None");
        let error_type =
            carried.map_or_else(|| openai_error_type_for(status).to_owned(), str::to_owned);
        let param = self.param.clone().filter(|value| value != "None");
        ProxyException::new(ProxyExceptionInit {
            message: self.message.clone(),
            error_type,
            param,
            code: ExceptionCode::Status(i64::from(status)),
            headers: BTreeMap::new(),
            openai_code: None,
            provider_specific_fields: BTreeMap::new(),
        })
    }
}
