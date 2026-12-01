use betterlite_models::model_registration::JsonObject;
use serde::Deserialize;

use super::router::RouterFixture;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(crate) calls: Vec<Call>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Call {
    pub(crate) route: String,
    pub(crate) router: RouterFixture,
    #[serde(default)]
    pub(crate) body: JsonObject,
    #[serde(default)]
    pub(crate) team_id: Option<String>,
}
