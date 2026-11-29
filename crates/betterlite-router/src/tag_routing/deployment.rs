use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;

use crate::deployment_identity::spec::DeploymentSpec;
use crate::tag_matchers::candidates::DeploymentTags;

// One deployment as tag policy reads it: litellm_params tags and the model_info flags, nothing else.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagDeployment {
    pub id: String,
    pub model_name: String,
    pub tags: Vec<String>,
    pub tag_regex: Vec<String>,
    pub enable_tag_filtering: Option<bool>,
    pub allow_fail_open: bool,
}

impl TagDeployment {
    #[must_use]
    pub fn from_spec(spec: &DeploymentSpec) -> Self {
        Self {
            id: spec.id().unwrap_or_default().to_owned(),
            model_name: spec.model_name.clone(),
            tags: string_list(spec.litellm_params.get("tags")),
            tag_regex: string_list(spec.litellm_params.get("tag_regex")),
            enable_tag_filtering: model_info_flag(&spec.model_info, "enable_tag_filtering"),
            allow_fail_open: model_info_flag(&spec.model_info, "allow_fail_open") == Some(true),
        }
    }

    #[must_use]
    pub fn tags(&self) -> DeploymentTags {
        DeploymentTags {
            tags: (!self.tags.is_empty()).then(|| self.tags.clone()),
            tag_regex: (!self.tag_regex.is_empty()).then(|| self.tag_regex.clone()),
        }
    }

    #[must_use]
    pub fn has_tag_regex(&self) -> bool {
        !self.tag_regex.is_empty()
    }

    #[must_use]
    pub fn is_default_tagged(&self) -> bool {
        self.tags.iter().any(|tag| tag == "default")
    }
}

// litellm_params values of a wrong shape carry no tags, which is how tag matching itself reads them.
fn string_list(value: Option<&Json>) -> Vec<String> {
    let Some(Json::List(items)) = value else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| match item {
            Json::Text(text) => Some(text.clone()),
            Json::Null | Json::Bool(_) | Json::Number(_) | Json::List(_) | Json::Object(_) => None,
        })
        .collect()
}

// model_info.enable_tag_filtering is an override whenever it is not null, and only a literal true overrides to on.
fn model_info_flag(info: &JsonObject, name: &str) -> Option<bool> {
    match info.get(name) {
        None | Some(Json::Null) => None,
        Some(Json::Bool(flag)) => Some(*flag),
        Some(Json::Number(_) | Json::Text(_) | Json::List(_) | Json::Object(_)) => Some(false),
    }
}
