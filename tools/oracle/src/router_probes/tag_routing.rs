use betterlite_prompts::arguments::json::Object;
use betterlite_router::tag_matchers::candidates::MatchVia;
use betterlite_router::tag_routing::deployment::TagDeployment;
use betterlite_router::tag_routing::request::RequestKwargs;
use betterlite_router::tag_routing::service::{TagPolicy, TagRequest, TagRouter};
use serde::{Deserialize, Serialize};

use crate::router_probes::ProbeOutput;
use crate::router_probes::error::OperationError;
use crate::router_probes::random::InjectedRandom;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub model: String,
    #[serde(default)]
    pub deployments: Vec<DeploymentInput>,
    #[serde(default)]
    pub policy: PolicyInput,
    #[serde(default)]
    pub request: Option<Object>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeploymentInput {
    pub id: String,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub tag_regex: Option<Vec<String>>,
    #[serde(default)]
    pub enable_tag_filtering: Option<bool>,
    #[serde(default)]
    pub allow_fail_open: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicyInput {
    #[serde(default)]
    pub enable_tag_filtering: Option<bool>,
    #[serde(default = "default_match_any")]
    pub match_any: bool,
    #[serde(default)]
    pub routing_prefix: String,
}

impl Default for PolicyInput {
    fn default() -> Self {
        Self {
            enable_tag_filtering: None,
            match_any: true,
            routing_prefix: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub selected: Vec<String>,
    pub diagnostic: Option<DiagnosticOutput>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiagnosticOutput {
    pub matched_deployment: String,
    pub matched_via: MatchVia,
    pub matched_value: String,
    pub request_tags: Vec<String>,
    pub user_agent: String,
}

const fn default_match_any() -> bool {
    true
}

pub(crate) fn run(
    input: &Input,
    _random: &mut InjectedRandom<'_>,
) -> Result<ProbeOutput, OperationError> {
    let deployments: Vec<TagDeployment> = input
        .deployments
        .iter()
        .map(|deployment| tagged(&input.model, deployment))
        .collect();
    let kwargs = input
        .request
        .as_ref()
        .map(|object| RequestKwargs::from_object(object, &input.model));
    let outcome = TagRouter {
        policy: policy(&input.policy),
    }
    .route(&TagRequest {
        model: &input.model,
        group: None,
        healthy: &deployments,
        kwargs: kwargs.as_ref(),
    })
    .map_err(|error| OperationError::InvalidRequest {
        message: error.to_string(),
    })?;
    let selected = outcome
        .selected
        .iter()
        .filter_map(|index| input.deployments.get(*index))
        .map(|deployment| deployment.id.clone())
        .collect();
    let diagnostic = outcome.diagnostic.map(|diagnostic| DiagnosticOutput {
        matched_deployment: diagnostic.matched_deployment,
        matched_via: diagnostic.matched_via,
        matched_value: diagnostic.matched_value,
        request_tags: diagnostic.request_tags,
        user_agent: diagnostic.user_agent,
    });
    Ok(ProbeOutput::TagRouting(Output {
        selected,
        diagnostic,
    }))
}

fn tagged(model: &str, input: &DeploymentInput) -> TagDeployment {
    TagDeployment {
        id: input.id.clone(),
        model_name: model.to_owned(),
        tags: input.tags.clone().unwrap_or_default(),
        tag_regex: input.tag_regex.clone().unwrap_or_default(),
        enable_tag_filtering: input.enable_tag_filtering,
        allow_fail_open: input.allow_fail_open,
    }
}

fn policy(input: &PolicyInput) -> TagPolicy {
    TagPolicy {
        enable_tag_filtering: input.enable_tag_filtering,
        match_any: input.match_any,
        routing_prefix: input.routing_prefix.clone(),
    }
}
