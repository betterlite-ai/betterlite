use std::sync::Arc;

use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_sdk::call_setup::RequestMap;
use betterlite_sdk::router_completion::RouterSettings;
use betterlite_sdk::router_completion::ports::DeploymentClients;
use betterlite_sdk::router_completion::types::{Deployment, DeploymentSlot, RouterError};
use betterlite_sdk::router_generic::ports::GenericDeployments;

pub(crate) const METADATA: &str = "metadata";
pub(crate) const LITELLM_METADATA: &str = "litellm_metadata";

// B303's _update_kwargs_with_deployment over the router settings.
pub(crate) struct DeploymentUpdate {
    settings: Arc<RouterSettings>,
}

impl DeploymentUpdate {
    pub(crate) fn new(settings: Arc<RouterSettings>) -> Self {
        Self { settings }
    }
}

impl DeploymentClients for DeploymentUpdate {
    fn update(&self, deployment: &Deployment, request: &mut RequestMap) -> Result<(), RouterError> {
        update_with_deployment(deployment, self.settings.as_ref(), request, METADATA)
    }

    fn sync_client(&self, _deployment: &Deployment, _request: &RequestMap) -> Json {
        Json::Null
    }

    fn async_client(&self, _deployment: &Deployment, _request: &RequestMap) -> Json {
        Json::Null
    }

    fn slot(
        &self,
        _deployment: &Deployment,
        _request: &RequestMap,
    ) -> Option<Box<dyn DeploymentSlot>> {
        None
    }
}

impl GenericDeployments for DeploymentUpdate {
    fn update(
        &self,
        deployment: &Deployment,
        request: &mut RequestMap,
        function_name: &str,
    ) -> Result<(), RouterError> {
        let metadata_key = router_metadata_variable_name(function_name);
        update_with_deployment(deployment, self.settings.as_ref(), request, metadata_key)
    }
}

// _get_router_metadata_variable_name: only the batch, file and generic routes use litellm_metadata.
pub(crate) fn router_metadata_variable_name(function_name: &str) -> &'static str {
    const LITELLM_METADATA_METHODS: [&str; 5] = [
        "batch",
        "generic_api_call",
        "_acreate_batch",
        "file",
        "_ageneric_api_call_with_fallbacks",
    ];
    if LITELLM_METADATA_METHODS
        .iter()
        .any(|method| function_name.contains(method))
    {
        LITELLM_METADATA
    } else {
        METADATA
    }
}

// _update_kwargs_with_deployment: tools, the deployment stamp, then the router defaults.
fn update_with_deployment(
    deployment: &Deployment,
    settings: &RouterSettings,
    request: &mut RequestMap,
    metadata_key: &str,
) -> Result<(), RouterError> {
    merge_tools(&deployment.litellm_params, request);
    stamp_deployment(deployment, request, metadata_key)?;
    apply_defaults(settings, request, metadata_key)
}

// The deployment's logging stamp, its model_info kwarg and the timeout that beats the router default.
fn stamp_deployment(
    deployment: &Deployment,
    request: &mut RequestMap,
    metadata_key: &str,
) -> Result<(), RouterError> {
    let model_info = deployment.model_info.clone();
    let deployment_model = deployment
        .litellm_params
        .get("model")
        .cloned()
        .unwrap_or(Json::Null);
    let api_base = deployment
        .litellm_params
        .get("api_base")
        .cloned()
        .unwrap_or(Json::Null);
    let bucket = request
        .entry(metadata_key.to_owned())
        .or_insert_with(|| Json::Object(JsonObject::new()));
    if matches!(bucket, Json::Null) {
        *bucket = Json::Object(JsonObject::new());
    }
    let Json::Object(metadata) = bucket else {
        return Err(RouterError::from(format!(
            "the {metadata_key} value must be an object"
        )));
    };
    metadata.insert(String::from("deployment"), deployment_model);
    metadata.insert(String::from("model_info"), Json::Object(model_info.clone()));
    metadata.insert(String::from("api_base"), api_base);
    metadata.insert(
        String::from("deployment_model_name"),
        Json::Text(deployment.model_name.clone()),
    );
    request.insert(String::from("model_info"), Json::Object(model_info));
    let timeout = request
        .get("timeout")
        .filter(|value| !matches!(value, Json::Null))
        .or_else(|| deployment.litellm_params.get("timeout"))
        .filter(|value| !matches!(value, Json::Null))
        .cloned();
    if let Some(value) = timeout {
        request.insert(String::from("timeout"), value);
    }
    Ok(())
}

// _merge_tools_from_deployment: deployment tools first, then the request's own.
fn merge_tools(params: &JsonObject, request: &mut RequestMap) {
    let deployment_tools = tools_of(params.get("tools"));
    let request_tools = tools_of(request.get("tools"));
    if !deployment_tools.is_empty() || !request_tools.is_empty() {
        let mut merged = deployment_tools;
        merged.extend(request_tools);
        request.insert(String::from("tools"), Json::List(merged));
    }
    if !request.contains_key("tool_choice")
        && let Some(choice) = params.get("tool_choice")
        && !matches!(choice, Json::Null)
    {
        request.insert(String::from("tool_choice"), choice.clone());
    }
}

fn tools_of(value: Option<&Json>) -> Vec<Json> {
    match value {
        Some(Json::List(items)) => items.clone(),
        None
        | Some(Json::Null | Json::Bool(_) | Json::Number(_) | Json::Text(_) | Json::Object(_)) => {
            Vec::new()
        }
    }
}

// _update_kwargs_with_default_litellm_params: request values win over the router's defaults.
fn apply_defaults(
    settings: &RouterSettings,
    request: &mut RequestMap,
    metadata_key: &str,
) -> Result<(), RouterError> {
    let mut defaults = settings.default_litellm_params.clone();
    let metadata_defaults = match defaults.shift_remove("metadata") {
        None | Some(Json::Null) => JsonObject::new(),
        Some(Json::Object(fields)) => fields,
        Some(_) => return Err(RouterError::from("the metadata default must be an object")),
    };
    for (name, value) in defaults {
        if !matches!(value, Json::Null) {
            request.entry(name).or_insert(value);
        }
    }
    merge_metadata_defaults(request, metadata_key, metadata_defaults)
}

fn merge_metadata_defaults(
    request: &mut RequestMap,
    metadata_key: &str,
    defaults: JsonObject,
) -> Result<(), RouterError> {
    let bucket = request
        .entry(metadata_key.to_owned())
        .or_insert_with(|| Json::Object(JsonObject::new()));
    if matches!(bucket, Json::Null) {
        *bucket = Json::Object(JsonObject::new());
    }
    let Json::Object(fields) = bucket else {
        return Err(RouterError::from(format!(
            "the {metadata_key} value must be an object"
        )));
    };
    for (name, value) in defaults {
        fields.insert(name, value);
    }
    Ok(())
}
