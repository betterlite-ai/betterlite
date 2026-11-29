use thiserror::Error;

use crate::skills::content::inject::SkillContentError;

#[derive(Debug, Error)]
pub enum PreCallError {
    #[error("tools must be a list")]
    ToolsNotList,
    #[error(transparent)]
    Content(#[from] SkillContentError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}
