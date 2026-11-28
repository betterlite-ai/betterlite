use std::error::Error;

use thiserror::Error;

use super::branch::{ProviderBranch, branch_name};

// One branch's logging failure, or a branch whose handler is not built yet.
#[derive(Debug, Error)]
pub enum ProviderLogError {
    #[error("the {branch} pass-through logging handler failed: {source}")]
    Handler {
        branch: &'static str,
        #[source]
        source: Box<dyn Error + Send + Sync>,
    },
    #[error("the {branch} pass-through logging handler is not built yet")]
    NotBuilt { branch: &'static str },
}

impl ProviderLogError {
    // Every leaf error keeps its branch name, so the caller can say which provider failed.
    pub fn handler<E>(branch: ProviderBranch, source: E) -> Self
    where
        E: Error + Send + Sync + 'static,
    {
        Self::Handler {
            branch: branch_name(branch),
            source: Box::new(source),
        }
    }
}
