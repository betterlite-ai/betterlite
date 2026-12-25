use std::io;

pub mod cors;
mod tests;
pub mod ui_content;
pub mod ui_folder;

#[derive(Debug, thiserror::Error)]
pub enum AppSetupError {
    #[error("Source or target directory state invalid")]
    InvalidPopulateState,
    #[error("{source}")]
    Io {
        #[from]
        #[source]
        source: io::Error,
    },
}
