use std::error::Error as StdError;

use thiserror::Error;

use crate::search_tool_routes::state::PortFuture;

// boxed, so the server can hold the binary crate's object sync as a trait object
pub trait RouterSearchRefresh: Send + Sync {
    fn refresh(&self) -> PortFuture<'_, (), SearchRefreshError>;
}

#[derive(Debug, Error)]
#[error("{source}")]
pub struct SearchRefreshError {
    // the reload lives in the binary crate, whose error type this crate cannot name
    #[source]
    pub source: Box<dyn StdError + Send + Sync>,
}

mod tests;
