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
    pub fn error(self) -> StudioBindingError {
        StudioBindingError::NotBuilt {
            operation: self.name(),
        }
    }
}

#[derive(Debug, Error)]
pub enum StudioBindingError {
    #[error("the {operation} operation is not built yet for the gemini provider")]
    NotBuilt { operation: &'static str },
    #[error("{message}")]
    Adapter { message: String },
}
