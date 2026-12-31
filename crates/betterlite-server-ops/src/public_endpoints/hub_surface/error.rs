use thiserror::Error;

use crate::public_endpoints::blog_feed::error::LocalPostsError;

#[derive(Debug, Error)]
pub enum HubSurfaceError {
    #[error("the adopted model cost map could not be serialized")]
    CostMap(#[source] serde_json::Error),
    #[error("the local blog posts backup could not be loaded")]
    BlogBackup(#[source] LocalPostsError),
}
