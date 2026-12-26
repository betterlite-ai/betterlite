use betterlite_models::decisions::Json;
use betterlite_models::model_registration::JsonObject;
use betterlite_router::complexity_scoring::decision::RoutingDecision;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_router::strategy_router_kind::{StrategyRouterKind, classify_strategy_router_model};
use betterlite_server_base::json_body::BodyError;
use betterlite_server_management::member_router_writes::body::{
    CONFIG_FIELD, DEFAULT_MODEL_FIELD, object, text,
};
use serde::{Deserialize, Serialize};

use self::error::RoutingTestError;
use crate::router_preview_validation::error::PreviewError;
use crate::router_preview_validation::validate;

pub mod error;
mod tests;

// DEFAULT_ROUTING_TEST_ROUTER_NAME, the router name the decision reports when the body names none
pub const ROUTER_NAME: &str = "auto_router_routing_test";

// AutoRouterRoutingTestRequest: messages, system and tools reach the routing hook untranslated
#[derive(Debug, Deserialize)]
pub struct RoutingTest {
    pub prompt: Option<String>,
    pub messages: Option<Vec<JsonObject>>,
    pub system: Option<Json>,
    pub tools: Option<Vec<JsonObject>>,
    pub complexity_router_config: JsonObject,
    pub saved_model_id: Option<String>,
    pub default_model: Option<String>,
    #[serde(default = "default_router_name")]
    pub router_name: String,
    pub team_id: Option<String>,
}

fn default_router_name() -> String {
    ROUTER_NAME.to_owned()
}

// AutoRouterRoutingTestResponse
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutingAnswer {
    pub routed_model: String,
    pub routed_model_configured: bool,
    pub routing_decision: RoutingDecision,
}

impl RoutingTest {
    // the field validators in declaration order, then _resolve_request_carrier: prompt routes as one user turn
    pub fn messages(&self) -> Result<Vec<JsonObject>, BodyError> {
        self.fields()?;
        let refuse = |message: &str| {
            let detail = format!("Value error, {message}");
            Err(BodyError::value_error(&["body"], detail))
        };
        if self
            .prompt
            .as_deref()
            .is_some_and(|prompt| prompt.trim().is_empty())
        {
            return refuse("prompt must not be blank");
        }
        if self.messages.as_ref().is_some_and(Vec::is_empty) {
            return refuse("messages must not be empty");
        }
        match (&self.prompt, &self.messages) {
            (Some(prompt), None) => Ok(vec![JsonObject::from_iter([
                ("role".to_owned(), Json::Text("user".to_owned())),
                ("content".to_owned(), Json::Text(prompt.clone())),
            ])]),
            (None, Some(messages)) => Ok(messages.clone()),
            (Some(_), Some(_)) | (None, None) => {
                refuse("provide exactly one of prompt or messages")
            }
        }
    }

    // _reject_messages_no_surface_accepts, the system union, RequestComplexityRouterConfig and saved_model_id's min_length
    fn fields(&self) -> Result<(), BodyError> {
        for (index, message) in self.messages.iter().flatten().enumerate() {
            let role =
                matches!(message.get("role"), Some(Json::Text(name)) if !name.trim().is_empty());
            let content = matches!(
                message.get("content"),
                None | Some(Json::Null | Json::Text(_) | Json::List(_))
            );
            let refusal = match (role, content) {
                (false, _) => format!("messages[{index}] needs a non-empty string role"),
                (true, false) => {
                    format!("messages[{index}] content must be a string, a list of blocks, or null")
                }
                (true, true) => continue,
            };
            let detail = format!("Value error, {refusal}");
            return Err(BodyError::value_error(&["body", "messages"], detail));
        }
        if self
            .system
            .as_ref()
            .is_some_and(|system| !system_shape(system))
        {
            let detail = "Input should be a valid string".to_owned();
            return Err(BodyError::value_error(&["body", "system"], detail));
        }
        runtime_objects(&self.complexity_router_config)?;
        if let Some(error) = validate(self.complexity_router_config.clone()).error {
            let location = ["body", "complexity_router_config"];
            return Err(BodyError::value_error(&location, error));
        }
        if self.saved_model_id.as_deref() == Some("") {
            let detail = "String should have at least 1 character".to_owned();
            return Err(BodyError::value_error(&["body", "saved_model_id"], detail));
        }
        Ok(())
    }

    // wire_body with the metadata and proxy_server_request slots the serving path starts from
    #[must_use]
    pub fn request_kwargs(&self, messages: &[JsonObject]) -> JsonObject {
        let rows = messages.iter().cloned().map(Json::Object).collect();
        let mut kwargs = JsonObject::from_iter([("messages".to_owned(), Json::List(rows))]);
        if let Some(system) = &self.system {
            kwargs.insert("system".to_owned(), system.clone());
        }
        if let Some(tools) = &self.tools {
            let listed = tools.iter().cloned().map(Json::Object).collect();
            kwargs.insert("tools".to_owned(), Json::List(listed));
        }
        kwargs.insert("metadata".to_owned(), Json::Object(JsonObject::new()));
        let request = JsonObject::from_iter([("body".to_owned(), Json::Null)]);
        kwargs.insert("proxy_server_request".to_owned(), Json::Object(request));
        kwargs
    }

    // _resolve_saved_routing_test's lookup checks; the answer is the name can_key_call_resolved_model checks
    pub fn saved_name<'saved>(
        &self,
        saved: Option<&'saved DeploymentSpec>,
        admin: bool,
    ) -> Result<&'saved str, RoutingTestError> {
        let Some(deployment) = saved else {
            return Err(RoutingTestError::from(PreviewError::Missing));
        };
        let info = &deployment.model_info;
        if matches!(info.get("blocked"), Some(Json::Bool(true))) {
            return Err(RoutingTestError::from(PreviewError::Missing));
        }
        if !admin && text(info.get("team_id")) != self.team_id.as_deref() {
            return Err(RoutingTestError::ForeignTeam);
        }
        Ok(text(info.get("team_public_model_name")).unwrap_or(deployment.model_name.as_str()))
    }

    // the saved deployment's config, default model and name replace the body's
    pub fn adopt(&mut self, deployment: &DeploymentSpec) -> Result<(), RoutingTestError> {
        let params = &deployment.litellm_params;
        let model = text(params.get("model")).unwrap_or_default();
        let kind = classify_strategy_router_model(model);
        let (Some(StrategyRouterKind::Complexity), Some(config)) =
            (kind, object(params.get(CONFIG_FIELD)))
        else {
            return Err(RoutingTestError::NotComplexity);
        };
        self.complexity_router_config.clone_from(config);
        self.default_model = text(params.get(DEFAULT_MODEL_FIELD)).map(str::to_owned);
        self.router_name.clone_from(&deployment.model_name);
        Ok(())
    }
}

// RequestComplexityRouterConfig types plugins and classifier_plugin as None: runtime objects are not settable over HTTP
fn runtime_objects(config: &JsonObject) -> Result<(), BodyError> {
    for field in ["plugins", "classifier_plugin"] {
        if !matches!(config.get(field), None | Some(Json::Null)) {
            let location = ["body", "complexity_router_config", field];
            let detail = "Input should be None".to_owned();
            return Err(BodyError::value_error(&location, detail));
        }
    }
    Ok(())
}

// str | Sequence[Mapping[str, object]]
fn system_shape(system: &Json) -> bool {
    match system {
        Json::Text(_) => true,
        Json::List(blocks) => blocks.iter().all(|block| matches!(block, Json::Object(_))),
        Json::Null | Json::Bool(_) | Json::Number(_) | Json::Object(_) => false,
    }
}
