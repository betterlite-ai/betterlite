use std::error::Error;

use thiserror::Error;

// The Gemini operations whose leaf tasks have not shipped yet: B087 owns files and B1067 File Search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnbuiltOperation {
    Files,
    FileSearch,
}

impl UnbuiltOperation {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::FileSearch => "file search",
        }
    }

    // The answer a deferred operation gives, the way an uninstalled catalog family answers Unavailable.
    #[must_use]
    pub const fn error(self) -> StudioBindingError {
        StudioBindingError::NotBuilt {
            operation: self.name(),
        }
    }
}

// A leaf failure keeps its own type and message: the credential, parameter, transform and body arms are told apart.
#[derive(Debug, Error)]
pub enum StudioBindingError {
    #[error("the {operation} operation is not built yet for the gemini provider")]
    NotBuilt { operation: &'static str },
    #[error("{source}")]
    Credential {
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
    #[error("{source}")]
    Parameters {
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
    #[error("{source}")]
    Request {
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
    #[error("{source}")]
    Encode {
        #[source]
        source: serde_json::Error,
    },
}
