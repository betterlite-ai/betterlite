use std::collections::BTreeSet;
use std::sync::Arc;

use betterlite_config::sections::settings::JsonValue;
use betterlite_error::proxy_model_not_found::{ProxyModelNotFoundError, route_endpoint};
use betterlite_openai::chat::deployment::ChatDeployment;
use betterlite_openai::chat::execution::ChatExecutor;
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_router::wildcard_catalog::{Candidate, PatternCatalog};
use secrecy::ExposeSecret as _;

use crate::messages_call::MessagesCallError;
use crate::messages_call::outcome::{MessagesDispatch, MessagesOutcome};
use crate::routing::simple_shuffle::pick_matching;

pub(super) struct SkillsRouting {
    executor: Arc<ChatExecutor>,
    dispatch: Arc<dyn MessagesDispatch>,
    model_names: BTreeSet<String>,
    deployment_names: BTreeSet<String>,
    patterns: PatternCatalog,
}

impl SkillsRouting {
    pub(super) fn new(
        executor: Arc<ChatExecutor>,
        dispatch: Arc<dyn MessagesDispatch>,
    ) -> Arc<Self> {
        let mut patterns = PatternCatalog::default();
        for deployment in &executor.deployments {
            if !deployment.model_group.contains('*') {
                continue;
            }
            let candidate = Candidate {
                model_id: Some(deployment.model_id.clone()),
                model: deployment.litellm_model.clone(),
            };
            if let Err(error) = patterns.add_pattern(&deployment.model_group, candidate) {
                tracing::warn!(
                    %error,
                    model_group = %deployment.model_group,
                    "ignoring an advisor wildcard pattern that does not compile"
                );
            }
        }
        let model_names = executor
            .deployments
            .iter()
            .map(|deployment| deployment.model_group.clone())
            .collect();
        let deployment_names = executor
            .deployments
            .iter()
            .map(|deployment| deployment.litellm_model.clone())
            .collect();
        Arc::new(Self {
            executor,
            dispatch,
            model_names,
            deployment_names,
            patterns,
        })
    }

    pub(super) fn is_recognized_model(&self, model: &str) -> bool {
        self.model_names.contains(model) || self.deployment_by_id(model).is_some()
    }

    pub(super) fn is_deployment_name(&self, model: &str) -> bool {
        self.deployment_names.contains(model)
    }

    pub(super) fn serves(&self, model: &str) -> bool {
        self.is_recognized_model(model) || self.matches_pattern(model)
    }

    pub(super) fn matches_pattern(&self, model: &str) -> bool {
        self.patterns.route(model, None).is_some()
    }

    pub(super) fn matching_deployments(
        &self,
        model: &str,
        specific_deployment: bool,
    ) -> Vec<&ChatDeployment> {
        if specific_deployment {
            return matching_deployments(self.executor.deployments.as_slice(), model, true);
        }
        let group: Vec<&ChatDeployment> = self
            .executor
            .deployments
            .iter()
            .filter(|deployment| deployment.model_group == model)
            .collect();
        if !group.is_empty() {
            return group;
        }
        if let Some(deployment) = self.deployment_by_id(model) {
            return vec![deployment];
        }
        self.pattern_deployments(model)
    }

    pub(super) async fn anthropic_messages(
        &self,
        mut data: JsonMap,
        specific_deployment: bool,
    ) -> Result<MessagesOutcome, MessagesCallError> {
        let model = data
            .get("model")
            .and_then(JsonValue::as_str)
            .unwrap_or_default()
            .to_owned();
        let Some((deployment, resolved)) = self.resolve_deployment(&model, specific_deployment)
        else {
            return Err(MessagesCallError::NotFound(ProxyModelNotFoundError::new(
                route_endpoint("anthropic_messages").unwrap_or("anthropic_messages"),
                &model,
                true,
            )));
        };
        write_deployment(&mut data, deployment, &resolved);
        let mut outcome = self.dispatch.dispatch(data).await?;
        let hidden = outcome.hidden_mut();
        hidden.insert(
            "model_id".to_owned(),
            JsonValue::String(deployment.model_id.clone()),
        );
        hidden.insert(
            "api_base".to_owned(),
            JsonValue::String(deployment.api_base.clone()),
        );
        Ok(outcome)
    }

    fn resolve_deployment(
        &self,
        model: &str,
        specific_deployment: bool,
    ) -> Option<(&ChatDeployment, String)> {
        if specific_deployment {
            let matching: Vec<&ChatDeployment> = self
                .executor
                .deployments
                .iter()
                .filter(|deployment| deployment.litellm_model == model)
                .collect();
            let picked =
                pick_matching(&self.executor, model, &matching, "a deployment name").ok()?;
            return Some((picked, picked.litellm_model.clone()));
        }
        let group: Vec<&ChatDeployment> = self
            .executor
            .deployments
            .iter()
            .filter(|deployment| deployment.model_group == model)
            .collect();
        if !group.is_empty() {
            let picked = pick_matching(&self.executor, model, &group, "a model group").ok()?;
            return Some((picked, picked.litellm_model.clone()));
        }
        if let Some(deployment) = self.deployment_by_id(model) {
            return Some((deployment, deployment.litellm_model.clone()));
        }
        self.pattern_route(model)
    }

    fn pattern_route(&self, model: &str) -> Option<(&ChatDeployment, String)> {
        let candidates = self.patterns.route(model, None)?;
        let mut matching = Vec::new();
        for candidate in candidates {
            let Some(model_id) = candidate.model_id.as_deref() else {
                continue;
            };
            if let Some(deployment) = self.deployment_by_id(model_id) {
                matching.push((deployment, candidate.model));
            }
        }
        match matching.len() {
            0 => None,
            1 => matching.pop(),
            _ => {
                let deployments: Vec<&ChatDeployment> =
                    matching.iter().map(|(deployment, _)| *deployment).collect();
                let picked = pick_matching(
                    &self.executor,
                    model,
                    &deployments,
                    "an advisor pattern deployment",
                )
                .ok()?;
                matching
                    .into_iter()
                    .find(|(deployment, _)| deployment.model_id == picked.model_id)
            }
        }
    }

    fn pattern_deployments(&self, model: &str) -> Vec<&ChatDeployment> {
        let Some(candidates) = self.patterns.route(model, None) else {
            return Vec::new();
        };
        let mut deployments = Vec::new();
        for candidate in &candidates {
            let Some(model_id) = candidate.model_id.as_deref() else {
                continue;
            };
            if let Some(deployment) = self.deployment_by_id(model_id) {
                deployments.push(deployment);
            }
        }
        deployments
    }

    fn deployment_by_id(&self, model: &str) -> Option<&ChatDeployment> {
        self.executor
            .deployments
            .iter()
            .find(|deployment| deployment.model_id == model)
    }
}

pub(super) fn matching_deployments<'deployment>(
    deployments: &'deployment [ChatDeployment],
    model: &str,
    specific_deployment: bool,
) -> Vec<&'deployment ChatDeployment> {
    deployments
        .iter()
        .filter(|deployment| matches_model(deployment, model, specific_deployment))
        .collect()
}

fn matches_model(deployment: &ChatDeployment, model: &str, specific_deployment: bool) -> bool {
    if specific_deployment {
        deployment.litellm_model == model
    } else {
        deployment.model_group == model
    }
}

// Router hands the picked deployment's wire settings to the provider call
fn write_deployment(data: &mut JsonMap, deployment: &ChatDeployment, model: &str) {
    data.insert("model".to_owned(), JsonValue::String(model.to_owned()));
    data.insert(
        "api_base".to_owned(),
        JsonValue::String(deployment.api_base.clone()),
    );
    if let Some(api_key) = &deployment.api_key {
        data.insert(
            "api_key".to_owned(),
            JsonValue::String(api_key.expose_secret().to_owned()),
        );
    }
    data.insert(
        "timeout".to_owned(),
        JsonValue::from(deployment.timeout_seconds),
    );
    write_model_info(data, &deployment.model_id);
}

// Router sets litellm_metadata.model_info.id so the provider call finds the deployment it picked
fn write_model_info(data: &mut JsonMap, model_id: &str) {
    let metadata = data
        .entry("litellm_metadata".to_owned())
        .or_insert_with(|| JsonValue::Object(JsonMap::new()));
    if !metadata.is_object() {
        *metadata = JsonValue::Object(JsonMap::new());
    }
    if let JsonValue::Object(fields) = metadata {
        let info = fields
            .entry("model_info".to_owned())
            .or_insert_with(|| JsonValue::Object(JsonMap::new()));
        if !info.is_object() {
            *info = JsonValue::Object(JsonMap::new());
        }
        if let JsonValue::Object(info_fields) = info {
            info_fields.insert("id".to_owned(), JsonValue::String(model_id.to_owned()));
        }
    }
}
