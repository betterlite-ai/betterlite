use thiserror::Error;

use crate::skills::content::inject::SkillContentError;

#[derive(Debug, Error)]
pub enum PreCallError {
    #[error("tools must be a list")]
    ToolsNotList,
    #[error(transparent)]
    Content(Box<SkillContentError>),
    #[error(transparent)]
    Json(Box<serde_json::Error>),
}

impl From<SkillContentError> for PreCallError {
    fn from(source: SkillContentError) -> Self {
        Self::Content(Box::new(source))
    }
}

impl From<serde_json::Error> for PreCallError {
    fn from(source: serde_json::Error) -> Self {
        Self::Json(Box::new(source))
    }
}
