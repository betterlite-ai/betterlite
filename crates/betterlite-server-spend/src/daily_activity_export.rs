pub mod csv;
pub mod error;
pub mod filename;
pub mod query;
pub mod route;
pub mod stream;
#[cfg(any(test, feature = "testing"))]
pub mod testing;
pub mod wire;

mod tests;

// rules.yaml bounded-inputs: LiteLLM streams every row the repository yields, so this export stops here
pub const EXPORT_MAX_ROWS: usize = 1_000_000;

// LiteLLM's `file_format: Literal["csv", "json"]` query parameter
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileFormat {
    Csv,
    Json,
}

impl FileFormat {
    #[must_use]
    pub const fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Json => "json",
        }
    }

    // Starlette appends the charset to a text/* media type and leaves application/json alone
    #[must_use]
    pub const fn media_type(self) -> &'static str {
        match self {
            Self::Csv => "text/csv; charset=utf-8",
            Self::Json => "application/json",
        }
    }
}
