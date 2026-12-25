use serde::{Deserialize, Serialize};
use serde_with::{DefaultOnNull, serde_as};

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    #[default]
    Info,
    Warning,
    Error,
}

#[serde_as]
#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Banner {
    #[serde_as(as = "DefaultOnNull")]
    pub enabled: bool,
    #[serde_as(as = "DefaultOnNull")]
    pub message: String,
    #[serde_as(as = "DefaultOnNull")]
    pub severity: Severity,
    #[serde_as(as = "DefaultOnNull")]
    pub revision: String,
}

#[derive(Serialize)]
pub struct Published {
    pub message: &'static str,
    pub banner: Banner,
}

#[serde_as]
#[derive(Default, Deserialize)]
#[serde(default)]
pub(super) struct Update {
    #[serde_as(as = "DefaultOnNull")]
    pub(super) enabled: bool,
    #[serde_as(as = "DefaultOnNull")]
    pub(super) message: String,
    #[serde_as(as = "DefaultOnNull")]
    pub(super) severity: Severity,
}
