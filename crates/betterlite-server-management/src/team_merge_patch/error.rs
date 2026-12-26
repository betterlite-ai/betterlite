use betterlite_error::proxy_exception::ProxyException;

// The three shapes patch_team's except hands to handle_exception_on_proxy.
#[derive(Debug, thiserror::Error)]
pub enum TeamMergePatchError {
    #[error("{message}")]
    Http { status: u16, message: String },
    #[error(transparent)]
    Proxy(Box<ProxyException>),
    #[error("{message}")]
    Failure {
        status_code: Option<u16>,
        message: String,
    },
}

impl TeamMergePatchError {
    #[must_use]
    pub fn http(status: u16, message: &str) -> Self {
        Self::Http {
            status,
            message: message.to_owned(),
        }
    }

    #[must_use]
    pub fn failure(status_code: Option<u16>, message: &str) -> Self {
        Self::Failure {
            status_code,
            message: message.to_owned(),
        }
    }
}
